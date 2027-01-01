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
# Who runs as what:
#
#   merkebd        the user `merkeb`. Its data (accounts, keys, backups) is in
#                  /var/lib/merkeb/server, which only that user can open.
#   merkeb-agent   root. It creates a system user for every app and starts the
#                  app as that user in a systemd unit of its own, so an app
#                  can read neither merkeb's files nor another app's.
#   PostgreSQL     its tools are run by the agent as the user `merkeb`, the
#                  only one PostgreSQL lets create databases.
set -euo pipefail

ROLE="${ROLE:-}"                  # control | agent | upgrade | uninstall
BIN_DIR="${BIN_DIR:-}"            # directory holding already uploaded binaries, or
DOWNLOAD_URL="${DOWNLOAD_URL:-}"  # archive to download them from
DOWNLOAD_SHA256="${DOWNLOAD_SHA256:-}" # what the archive's SHA-256 must be
PUBLIC_HOST="${PUBLIC_HOST:-}"    # control: name or address clients connect to
API_PORT="${API_PORT:-8443}"      # control: port merkebd listens on
SERVER_URL="${SERVER_URL:-}"      # agent: where merkebd is
API_KEY="${API_KEY:-}"            # agent: key from `merkeb server create`
CA_CERT="${CA_CERT:-}"            # agent: certificate of merkebd, when self-signed
WITH_PROXY="${WITH_PROXY:-yes}"   # agent: install Caddy so apps can have domains
WITH_SWAP="${WITH_SWAP:-yes}"     # agent: add swap space when memory is short
ACME_EMAIL="${ACME_EMAIL:-}"      # agent: address given to the certificate authorities
RESTORE_FILE="${RESTORE_FILE:-}"  # control: a snapshot to put back before the first start
RESTORE_OFFSITE="${RESTORE_OFFSITE:-}" # control: yes to fetch the newest snapshot from the
                                  # storage named by the MERKEB_OFFSITE_* settings
RESTORE_SERVER="${RESTORE_SERVER:-}" # control: the server this machine takes the place of

KEEP_DATA="${KEEP_DATA:-no}"     # uninstall: yes to leave the data and the databases

PREFIX=/usr/local/bin
LIB=/usr/local/lib/merkeb
ETC=/etc/merkeb
DATA=/var/lib/merkeb
RUN_USER=merkeb
CADDY_DIR="$ETC/caddy"
CADDY_FILE=/etc/caddy/Caddyfile
# Only root and Caddy can open this, unlike the port Caddy takes commands
# on by default, which every program on the server can reach.
CADDY_ADMIN="unix//run/caddy/admin.sock"

# What this installer added to the server besides merkeb itself, so that
# removing merkeb takes away that much and nothing that was there before.
INSTALLED="$ETC/installed"
note_installed() {
    mkdir -p "$ETC"
    grep -qxF "$1" "$INSTALLED" 2>/dev/null || echo "$1" >> "$INSTALLED"
}
was_installed() { grep -qxF "$1" "$INSTALLED" 2>/dev/null; }

say() { echo "==> $*"; }
warn() { echo "warning: $*" >&2; }
fail() { echo "error: $*" >&2; exit 1; }

[ "$(id -u)" = "0" ] || fail "this script must run as root"
[ "$(uname -s)" = "Linux" ] || fail "only Linux servers are supported"
[ -d /run/systemd/system ] || fail "systemd is required, and it is not running on this server"

# Install packages with the package manager this system has: the names for
# apt, for dnf and for pacman. What the package manager printed is shown
# when it fails, and only then.
packages() {
    local apt="$1" dnf="$2" pacman="$3" log status=0
    log="$(mktemp)"
    if command -v apt-get >/dev/null; then
        # A new server is often still installing its first updates. Wait
        # for that instead of failing on the lock it holds.
        DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 update >"$log" 2>&1 || true
        # shellcheck disable=SC2086
        DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 install -y $apt >>"$log" 2>&1 || status=$?
    elif command -v dnf >/dev/null; then
        # shellcheck disable=SC2086
        dnf install -y $dnf >"$log" 2>&1 || status=$?
    elif command -v pacman >/dev/null; then
        # shellcheck disable=SC2086
        pacman -Sy --noconfirm --needed $pacman >"$log" 2>&1 || status=$?
    else
        echo "this system has none of apt-get, dnf and pacman" >"$log"
        status=1
    fi
    if [ "$status" != "0" ]; then
        echo "The package manager said:" >&2
        tail -n 15 "$log" | sed 's/^/    /' >&2
    fi
    rm -f "$log"
    return "$status"
}

# Copy the named binaries into place. The files they replace are kept as
# `.<name>.old`, to go back to. A running service keeps its old file until
# it is restarted, because the new one is moved over it in one step.
install_binaries() {
    local work src file
    work="$(mktemp -d)"
    if [ -n "$BIN_DIR" ]; then
        src="$BIN_DIR"
    elif [ -n "$DOWNLOAD_URL" ]; then
        command -v curl >/dev/null || packages curl curl curl || fail "curl is needed to download merkeb"
        say "Downloading $DOWNLOAD_URL"
        curl -fsSL --retry 3 "$DOWNLOAD_URL" -o "$work/release.tar.gz" \
            || fail "could not download $DOWNLOAD_URL"
        if [ -n "$DOWNLOAD_SHA256" ]; then
            echo "$DOWNLOAD_SHA256  $work/release.tar.gz" | sha256sum -c --status \
                || fail "the downloaded file is not the one that was published (its checksum differs). Nothing was installed."
        fi
        tar -xzf "$work/release.tar.gz" -C "$work"
        src="$work"
    else
        fail "no binaries given: set BIN_DIR or DOWNLOAD_URL"
    fi

    for name in "$@"; do
        file="$(find "$src" -maxdepth 2 -type f -name "$name" | head -n 1)"
        [ -n "$file" ] || fail "$name is missing from the uploaded files"
        # It must run here before it replaces anything: a file for another
        # kind of processor, or a broken upload, is found out now.
        chmod 755 "$file"
        timeout 10 "$file" --version >/dev/null 2>&1 </dev/null \
            || fail "$name does not run on this server ($(uname -m)). Nothing was changed."
    done
    for name in "$@"; do
        file="$(find "$src" -maxdepth 2 -type f -name "$name" | head -n 1)"
        [ ! -f "$PREFIX/$name" ] || cp -pf "$PREFIX/$name" "$PREFIX/.$name.old"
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

# Put back the binary that was there before `install_binaries`.
restore_binary() {
    [ -f "$PREFIX/.$1.old" ] || return 1
    cp -pf "$PREFIX/.$1.old" "$PREFIX/.$1.new" && mv -f "$PREFIX/.$1.new" "$PREFIX/$1"
}

ensure_user() {
    if ! id -u "$RUN_USER" >/dev/null 2>&1; then
        useradd --system --user-group --no-create-home --home-dir "$DATA" \
            --shell /usr/sbin/nologin "$RUN_USER"
        say "Created user $RUN_USER"
    fi
    mkdir -p "$ETC" "$DATA"
    # Everyone may pass through to what is theirs; nobody may look around.
    chown root:root "$DATA" "$ETC"
    chmod 711 "$DATA"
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

# The program listening on a TCP port, or nothing.
listener_on() {
    command -v ss >/dev/null || return 0
    ss -Hltnp "sport = :$1" 2>/dev/null | sed -n 's/.*users:(("\([^"]*\)".*/\1/p' | head -n 1
}

# Let TCP ports through the firewall that runs on this server, when one
# does. Where none is active nothing is changed. The firewall of a hosting
# provider is outside the server and cannot be seen or opened from here.
open_ports() {
    local port opened=() tool=""
    if command -v ufw >/dev/null && ufw status 2>/dev/null | grep -q '^Status: active'; then
        tool=ufw
        for port in "$@"; do
            ufw status | grep -Eq "^$port(/tcp)?[[:space:]]+ALLOW" && continue
            ufw allow "$port/tcp" >/dev/null && opened+=("$port") && note_installed "port:ufw:$port"
        done
    elif command -v firewall-cmd >/dev/null && systemctl is-active --quiet firewalld; then
        tool=firewalld
        for port in "$@"; do
            firewall-cmd --quiet --query-port="$port/tcp" 2>/dev/null && continue
            firewall-cmd --quiet --permanent --add-port="$port/tcp" \
                && firewall-cmd --quiet --add-port="$port/tcp" && opened+=("$port") \
                && note_installed "port:firewalld:$port"
        done
    elif command -v iptables >/dev/null \
        && iptables -S INPUT 2>/dev/null | grep -Eq -- '^-P INPUT (DROP|REJECT)|-j (REJECT|DROP)'; then
        # Rules somebody wrote, or that came with the image (Oracle Cloud):
        # the ports are allowed ahead of whatever refuses.
        tool=iptables
        for port in "$@"; do
            iptables -C INPUT -p tcp --dport "$port" -j ACCEPT 2>/dev/null && continue
            iptables -I INPUT 1 -p tcp --dport "$port" -j ACCEPT && opened+=("$port") \
                && note_installed "port:iptables:$port"
        done
        if [ "${#opened[@]}" -gt 0 ]; then
            # Kept over a restart where the system has a place for it.
            if command -v netfilter-persistent >/dev/null; then
                netfilter-persistent save >/dev/null 2>&1 || true
            elif [ -f /etc/iptables/rules.v4 ]; then
                iptables-save > /etc/iptables/rules.v4
            elif [ -f /etc/sysconfig/iptables ]; then
                iptables-save > /etc/sysconfig/iptables
            else
                warn "port(s) ${opened[*]} were opened in iptables, but this system keeps no rules file: they close again when the server restarts."
            fi
        fi
    fi
    [ "${#opened[@]}" -eq 0 ] || say "Opened port(s) ${opened[*]} in the server's firewall ($tool)"
}

# ── The control server ─────────────────────────────────────────────────────

write_control_unit() {
    mkdir -p "$DATA/server"
    chown -R "$RUN_USER:$RUN_USER" "$DATA/server"
    # Accounts, the key that seals secrets and every backup are in here.
    chmod -R go-rwx "$DATA/server"

    cat > /etc/systemd/system/merkebd.service <<EOF
[Unit]
Description=merkeb control server
After=network-online.target
Wants=network-online.target

[Service]
User=$RUN_USER
Group=$RUN_USER
WorkingDirectory=$DATA/server
EnvironmentFile=$ETC/merkebd.env
ExecStart=$PREFIX/merkebd
Restart=always
RestartSec=2
LimitNOFILE=65536
# What it writes is for itself alone, and it can write nowhere else.
UMask=0077
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=$DATA/server
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
RestrictSUIDSGID=yes

[Install]
WantedBy=multi-user.target
EOF
}

new_setup_token() {
    head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n'
}

# Listen on IPv6 as well where the machine has it; that socket takes IPv4
# connections too.
bind_address() {
    if [ -e /proc/net/if_inet6 ] && [ "$(cat /proc/sys/net/ipv6/bindv6only 2>/dev/null)" = "0" ]; then
        echo "[::]"
    else
        echo "0.0.0.0"
    fi
}

# Put a snapshot of a merkeb server back, before merkebd starts for the
# first time on this machine.
restore_snapshot() {
    [ -n "$RESTORE_FILE" ] || [ "$RESTORE_OFFSITE" = "yes" ] || return 0
    local data="$DATA/server" file="" status=0
    local arguments=()
    if [ -f "$data/merkeb.db" ]; then
        fail "this server already holds a merkeb installation ($data). A snapshot is only put back on a server that has none."
    fi
    [ -n "${MERKEB_RECOVERY_KEY:-}" ] || fail "the recovery key is needed to open the snapshot"
    systemctl stop merkebd 2>/dev/null || true
    install -d -m 700 -o "$RUN_USER" -g "$RUN_USER" "$data"
    if [ -n "$RESTORE_FILE" ]; then
        [ -f "$RESTORE_FILE" ] || fail "$RESTORE_FILE not found"
        # Where the user merkebd runs as can read it.
        file="$data/restore-upload.mkb"
        mv -f "$RESTORE_FILE" "$file"
        chown "$RUN_USER:$RUN_USER" "$file"
        arguments+=("$file")
    else
        arguments+=(--offsite)
    fi
    [ -z "$RESTORE_SERVER" ] || arguments+=(--server "$RESTORE_SERVER")
    say "Putting the snapshot back"
    # The keys travel in the environment, never on a command line that
    # other users of the server could read.
    MERKEB_DATA_DIR="$data" runuser -u "$RUN_USER" --preserve-environment -- \
        "$PREFIX/merkebd" restore "${arguments[@]}" || status=$?
    rm -f "$file"
    if [ "$status" -ne 0 ]; then
        # Nothing half put back is left for the server to start from.
        rm -rf "$data"
        fail "the snapshot could not be put back"
    fi
    chown -R "$RUN_USER:$RUN_USER" "$data"
    chmod -R go-rwx "$data"
}

install_control() {

    [ -n "$PUBLIC_HOST" ] || fail "PUBLIC_HOST is required for the control server"
    local taken
    taken="$(listener_on "$API_PORT")"
    if [ -n "$taken" ] && [ "$taken" != "merkebd" ]; then
        fail "port $API_PORT is already used by '$taken' on this server. Choose another with --port."
    fi
    ensure_user
    install_binaries merkebd
    open_ports "$API_PORT"

    # Settings somebody added by hand survive setting up again, and so does
    # a choice of certificate other than the one merkeb makes itself.
    local file="$ETC/merkebd.env" kept="" tls="MERKEB_TLS=auto"
    if [ -f "$file" ]; then
        kept="$(grep -Ev '^(#|$|MERKEB_BIND=|MERKEB_DATA_DIR=|MERKEB_TLS=|MERKEB_TLS_HOSTS=)' "$file" || true)"
        tls="$(grep -E '^MERKEB_TLS=' "$file" | tail -n 1 || true)"
        [ -n "$tls" ] || tls="MERKEB_TLS=auto"
    fi
    # What creating the first account takes. Without it, whoever reaches
    # the port first between now and then would become the administrator.
    if ! printf '%s\n' "$kept" | grep -q '^MERKEB_SETUP_TOKEN=.'; then
        kept="$(printf '%s\n' "$kept" | grep -v '^MERKEB_SETUP_TOKEN=' || true)"
        kept="${kept:+$kept
}MERKEB_SETUP_TOKEN=$(new_setup_token)"
    fi
    {
        echo "# Written by the merkeb installer. Lines added below are kept."
        echo "MERKEB_BIND=$(bind_address):$API_PORT"
        echo "MERKEB_DATA_DIR=$DATA/server"
        echo "$tls"
        echo "MERKEB_TLS_HOSTS=$PUBLIC_HOST"
        [ -z "$kept" ] || echo "$kept"
    } > "$file.new"
    chown "root:$RUN_USER" "$file.new"
    chmod 640 "$file.new"
    mv -f "$file.new" "$file"

    restore_snapshot
    write_control_unit
    systemctl daemon-reload
    systemctl enable --quiet merkebd
    systemctl restart merkebd
    if ! wait_for_port "$API_PORT"; then
        journalctl -u merkebd -n 20 --no-pager >&2 || true
        fail "merkebd did not start"
    fi
    say "merkebd is running on port $API_PORT"

    # The client pins this certificate, so hand it back.
    if [ -f "$DATA/server/tls/server.crt" ]; then
        echo "-----MERKEB-CERTIFICATE-----"
        cat "$DATA/server/tls/server.crt"
        echo "-----MERKEB-CERTIFICATE-END-----"
    fi
    echo "-----MERKEB-SETUP-TOKEN-----"
    sed -n 's/^MERKEB_SETUP_TOKEN=//p' "$file" | tail -n 1
    echo "-----MERKEB-SETUP-TOKEN-END-----"
}

# ── The agent ──────────────────────────────────────────────────────────────

# Make Caddy take commands on a socket instead of a local port. Returns 1
# when the Caddyfile already chooses for itself.
secure_caddy_admin() {
    grep -qF "admin $CADDY_ADMIN" "$CADDY_FILE" 2>/dev/null && return 0
    if grep -Eq '^[[:space:]]*admin[[:space:]]' "$CADDY_FILE" 2>/dev/null; then
        return 1
    fi
    local first new
    new="$(mktemp)"
    first="$(grep -Ev '^[[:space:]]*(#|$)' "$CADDY_FILE" 2>/dev/null | head -n 1 | tr -d '[:space:]')"
    if [ "$first" = "{" ]; then
        # There are global options already: this one joins them.
        awk -v line="	admin $CADDY_ADMIN" '
            !done && /^[[:space:]]*\{[[:space:]]*$/ { print; print line; done = 1; next }
            { print }' "$CADDY_FILE" > "$new"
    else
        {
            echo "# Added by merkeb: Caddy takes commands on a socket only root can open."
            echo "{"
            echo "	admin $CADDY_ADMIN"
            echo "}"
            echo
            cat "$CADDY_FILE" 2>/dev/null || true
        } > "$new"
    fi
    cat "$new" > "$CADDY_FILE"
    rm -f "$new"
}

# Give Caddy the address certificate authorities may write to. With one,
# Caddy also asks a second authority when the first refuses.
set_caddy_email() {
    [ -n "$ACME_EMAIL" ] || return 0
    case "$ACME_EMAIL" in
        *[!A-Za-z0-9._%+@-]* | *@*@* | @* | *@ ) fail "'$ACME_EMAIL' is not an email address" ;;
        *@*.*) ;;
        *) fail "'$ACME_EMAIL' is not an email address" ;;
    esac
    grep -qxF "	email $ACME_EMAIL" "$CADDY_FILE" && return 0
    local new first
    new="$(mktemp)"
    first="$(grep -Ev '^[[:space:]]*(#|$)' "$CADDY_FILE" 2>/dev/null | head -n 1 | tr -d '[:space:]')"
    if [ "$first" = "{" ]; then
        # In the global options: in place of an address already there.
        awk -v line="	email $ACME_EMAIL" '
            !opened && /^[[:space:]]*\{[[:space:]]*$/ { print; print line; opened = 1; inside = 1; next }
            inside && /^[[:space:]]*email[[:space:]]/ { next }
            inside && /^\}/ { inside = 0 }
            { print }' "$CADDY_FILE" > "$new"
    else
        {
            echo "{"
            echo "	email $ACME_EMAIL"
            echo "}"
            echo
            cat "$CADDY_FILE"
        } > "$new"
    fi
    cat "$new" > "$CADDY_FILE"
    rm -f "$new"
    say "Certificate authorities are given $ACME_EMAIL"
}

# The first two numbers of the Caddy here, as in "2 6".
caddy_numbers() {
    caddy version 2>/dev/null | sed -n 's/^v\{0,1\}\([0-9][0-9]*\)\.\([0-9][0-9]*\).*/\1 \2/p' | head -n 1
}

# Whether the Caddy here is from before 2.7. Such a one ends every open
# connection when its configuration changes, which is at each deploy:
# an app on several servers then loses its connections to its database.
caddy_is_old() {
    local major="" minor=""
    read -r major minor <<NUMBERS || true
$(caddy_numbers)
NUMBERS
    if [ -z "$major" ] || [ -z "$minor" ]; then
        return 1
    fi
    [ "$major" -lt 2 ] || { [ "$major" -eq 2 ] && [ "$minor" -lt 7 ]; }
}

# Take Caddy from the repository its makers keep, where the system's own
# package is old or missing.
newer_caddy() {
    local log status=0
    if command -v apt-get >/dev/null; then
        local key=/usr/share/keyrings/merkeb-caddy.asc list=/etc/apt/sources.list.d/merkeb-caddy.list
        command -v curl >/dev/null || packages "curl ca-certificates" curl curl || return 1
        if ! curl -fsSL --retry 3 --retry-delay 2 https://dl.cloudsmith.io/public/caddy/stable/gpg.key -o "$key.new" \
            || ! grep -q 'BEGIN PGP PUBLIC KEY BLOCK' "$key.new"; then
            rm -f "$key.new"
            return 1
        fi
        mv "$key.new" "$key"
        chmod 644 "$key"
        echo "deb [signed-by=$key] https://dl.cloudsmith.io/public/caddy/stable/deb/debian any-version main" > "$list"
        note_installed caddy-repository
        log="$(mktemp)"
        DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 update >"$log" 2>&1 || true
        # The Caddyfile here is merkeb's to change: it is kept as it is.
        DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 \
            -o Dpkg::Options::=--force-confold -o Dpkg::Options::=--force-confdef \
            install -y caddy >>"$log" 2>&1 || status=$?
        if [ "$status" != "0" ]; then
            echo "The package manager said:" >&2
            tail -n 15 "$log" | sed 's/^/    /' >&2
        fi
        rm -f "$log"
        return "$status"
    elif command -v dnf >/dev/null; then
        dnf install -y 'dnf-command(copr)' >/dev/null 2>&1 || return 1
        dnf copr enable -y @caddy/caddy >/dev/null 2>&1 || return 1
        note_installed copr-caddy
        dnf install -y caddy >/dev/null 2>&1 || true
        dnf upgrade -y caddy >/dev/null 2>&1 || return 1
    else
        return 1
    fi
}

# Install Caddy and make it load the site files the agent writes. Prints

# the lines for the agent's configuration.
setup_proxy() {
    local taken port
    if ! command -v caddy >/dev/null; then
        # Something else serves the web here. Taking its ports would break
        # it, and Caddy could not start anyway.
        for port in 80 443; do
            taken="$(listener_on "$port")"
            if [ -n "$taken" ]; then
                warn "'$taken' already listens on port $port, so Caddy was not installed and merkeb will not serve app domains here."
                warn "Apps still run, each on its own port: point '$taken' at them, or stop it and set the server up again."
                return 1
            fi
        done
        say "Installing Caddy"
        packages caddy caddy caddy || true
        # RHEL and its relatives do not carry Caddy: it comes from the
        # repository its makers keep for them.
        if ! command -v caddy >/dev/null && command -v dnf >/dev/null; then
            say "Adding Caddy's own package repository, which this system needs for it"
            if dnf install -y 'dnf-command(copr)' >/dev/null 2>&1 \
                && dnf copr enable -y @caddy/caddy >/dev/null 2>&1; then
                note_installed copr-caddy
                packages caddy caddy caddy || true
            fi
        fi
        # A system that carries no Caddy at all.
        if ! command -v caddy >/dev/null && command -v apt-get >/dev/null; then
            say "Adding Caddy's own package repository, which this system needs for it"
            newer_caddy || true
        fi
        ! command -v caddy >/dev/null || note_installed caddy
    fi
    # The Caddy some systems carry is years old. One that merkeb
    # installed is brought up to date, now and when the server is upgraded.
    if command -v caddy >/dev/null && was_installed caddy && caddy_is_old; then
        local had
        had="$(caddy_numbers | tr ' ' '.')"
        say "Caddy $had is old: taking a current one from Caddy's own package repository"
        if newer_caddy && ! caddy_is_old; then
            systemctl daemon-reload
            systemctl try-restart caddy >/dev/null 2>&1 || true
            say "Caddy is now $(caddy_numbers | tr ' ' '.')"
        else
            warn "A current Caddy could not be installed, so Caddy $had stays. Everything works with it; only an app on several servers makes its connections to its database again after each deploy on this server."
        fi
    fi
    if ! command -v caddy >/dev/null; then
        warn "Caddy could not be installed. Apps will run, but their domains will not be served."
        warn "Install Caddy (https://caddyserver.com/docs/install) and set the server up again."
        return 1
    fi

    mkdir -p "$CADDY_DIR" /etc/caddy /etc/systemd/system/caddy.service.d
    [ -f "$CADDY_FILE" ] || : > "$CADDY_FILE"
    [ -f "$CADDY_DIR/apps.caddy" ] || echo "# No apps yet." > "$CADDY_DIR/apps.caddy"
    # Only the agent, which is root, writes what Caddy serves.
    chown -R root:root "$CADDY_DIR"
    chmod 755 "$CADDY_DIR"
    chmod 644 "$CADDY_DIR"/*.caddy

    local before admin_ok=yes restart=no dropin=/etc/systemd/system/caddy.service.d/merkeb.conf
    before="$(mktemp)"
    cp -p "$CADDY_FILE" "$before"
    [ -f "$dropin" ] || restart=yes

    # Keep whatever the server already serves and add our sites to it.
    local import_line="import $CADDY_DIR/*.caddy"
    if ! grep -qF "$import_line" "$CADDY_FILE"; then
        printf '\n# Sites of apps deployed with merkeb.\n%s\n' "$import_line" >> "$CADDY_FILE"
    fi
    secure_caddy_admin || admin_ok=no
    set_caddy_email
    cat > "$dropin" <<EOF
# Written by the merkeb installer: a place for Caddy's command socket.
[Service]
RuntimeDirectory=caddy
RuntimeDirectoryMode=0750
EOF

    if ! caddy validate --config "$CADDY_FILE" --adapter caddyfile >/dev/null 2>&1; then
        local problem
        problem="$(caddy validate --config "$CADDY_FILE" --adapter caddyfile 2>&1 | tail -n 3)"
        cat "$before" > "$CADDY_FILE"
        rm -f "$before" "$dropin"
        warn "Caddy does not accept its configuration with merkeb's sites added, so $CADDY_FILE was left as it was:"
        warn "$problem"
        warn "merkeb will not serve app domains on this server until that is fixed and the server is set up again."
        return 1
    fi
    cmp -s "$before" "$CADDY_FILE" || restart=yes
    rm -f "$before"

    systemctl daemon-reload
    systemctl enable --quiet caddy 2>/dev/null || true
    systemctl is-active --quiet caddy || restart=yes
    # Restarting drops every connection to every site: only when something
    # changed, which on an upgrade is the exception.
    if [ "$restart" = "yes" ] && ! systemctl restart caddy; then
        journalctl -u caddy -n 10 --no-pager >&2 || true
        warn "Caddy did not start. Apps will run, but their domains will not be served."
        return 1
    fi
    if [ "$admin_ok" = "yes" ]; then
        PROXY_LINES="caddy_dir = \"$CADDY_DIR\"
caddy_reload = \"caddy reload --config $CADDY_FILE --adapter caddyfile --address $CADDY_ADMIN\""
    else
        # A socket of the system's own choosing (Arch ships one) is as
        # closed to apps as merkeb's; a port on localhost is not.
        if ! grep -Eq '^[[:space:]]*admin[[:space:]]+unix/' "$CADDY_FILE"; then
            warn "$CADDY_FILE sets Caddy's 'admin' address itself, so merkeb left it. If it is a local port, every app on this server can change what Caddy serves."
        fi
        PROXY_LINES="caddy_dir = \"$CADDY_DIR\""
    fi
    open_ports 80 443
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
        warn "this server has ${memory} MB of memory and too little free disk for swap space. Large builds may run out of memory."
        return 0
    fi

    # fallocate is instant, but some filesystems cannot swap on such a file.
    fallocate -l 2G /swapfile 2>/dev/null \
        || dd if=/dev/zero of=/swapfile bs=1M count=2048 status=none
    chmod 600 /swapfile
    if mkswap /swapfile >/dev/null 2>&1 && swapon /swapfile 2>/dev/null; then
        grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >> /etc/fstab
        note_installed swap
        say "Small server (${memory} MB of memory): added 2 GB of swap space for builds"
    else
        rm -f /swapfile
        warn "swap space could not be turned on. Large builds may run out of memory."
    fi
}

# A compiler, make and git: packages with native parts (many npm and pip
# packages, anything in Rust or Go with C code) cannot be built without them.
ensure_build_tools() {
    if command -v cc >/dev/null && command -v make >/dev/null && command -v git >/dev/null; then
        return 0
    fi
    say "Installing build tools (compiler, make, git)"
    if packages "build-essential git" "gcc gcc-c++ make git" "base-devel git"; then
        note_installed build-tools
    else
        warn "build tools could not be installed. Apps whose packages compile native code will fail to build."
    fi
}

# The scripts the agent runs the first time a database of a kind is asked
# for. One installs PostgreSQL and gives the agent a role in it that may
# create databases and nothing more, the other installs MariaDB for MySQL
# databases. Safe to run again: they only add what is missing.
ensure_database_installer() {
    mkdir -p "$LIB"
    cat > "$LIB/install-postgres" <<'INSTALLER'
#!/bin/sh
# Installs PostgreSQL and gives the merkeb agent a role in it that may
# create databases. Written by the merkeb installer; run by the agent.
set -eu
cd /
export DEBIAN_FRONTEND=noninteractive

if ! command -v psql >/dev/null 2>&1 || ! command -v pg_dump >/dev/null 2>&1; then
    if command -v apt-get >/dev/null 2>&1; then
        apt-get -o DPkg::Lock::Timeout=600 update >/dev/null 2>&1 || true
        apt-get -o DPkg::Lock::Timeout=600 install -y postgresql >/dev/null
    elif command -v dnf >/dev/null 2>&1; then
        dnf install -y postgresql-server >/dev/null
        [ -f /var/lib/pgsql/data/PG_VERSION ] || postgresql-setup --initdb >/dev/null
    elif command -v pacman >/dev/null 2>&1; then
        pacman -Sy --noconfirm --needed postgresql >/dev/null
        [ -f /var/lib/postgres/data/PG_VERSION ] || runuser -u postgres -- sh -c "initdb -D /var/lib/postgres/data" >/dev/null
    else
        echo "PostgreSQL cannot be installed here: no apt-get, dnf or pacman" >&2
        exit 1
    fi
    # Noted, so that removing merkeb can remove it again.
    mkdir -p /etc/merkeb
    grep -qxF postgresql /etc/merkeb/installed 2>/dev/null || echo postgresql >> /etc/merkeb/installed
fi
systemctl enable --now postgresql >/dev/null 2>&1 || true

# Not `su`: on some systems (Arch) the postgres account is made expired,
# which `su` refuses even for root.
run_sql() { runuser -u postgres -- sh -c "psql -X -q -tA -v ON_ERROR_STOP=1"; }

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
# The users of the databases merkeb creates are all members of this role,
# which is how the login rule below applies to them and to nobody else.
if [ "$(echo "SELECT 1 FROM pg_roles WHERE rolname = 'RUN_USER_apps'" | run_sql)" != "1" ]; then
    echo "CREATE ROLE RUN_USER_apps NOLOGIN ADMIN RUN_USER" | run_sql
fi
run_sql <<'SQL'
DO $$
DECLARE r record;
BEGIN
    FOR r IN
        SELECT rolname FROM pg_roles
        WHERE rolcanlogin AND NOT rolsuper
          AND rolname NOT IN ('RUN_USER', 'RUN_USER_apps') AND rolname NOT LIKE 'pg\_%'
          AND pg_has_role('RUN_USER', oid, 'MEMBER')
          AND NOT pg_has_role(oid, 'RUN_USER_apps', 'MEMBER')
    LOOP
        EXECUTE format('GRANT RUN_USER_apps TO %I', r.rolname);
    END LOOP;
END $$;
SQL

# Apps connect over localhost with a password. The rule is for the users
# of merkeb's databases only: how anybody else logs in to a PostgreSQL that
# was here before is not touched.
hba="$(echo "SHOW hba_file" | run_sql)"
if [ -f "$hba" ] && ! grep -qF "+RUN_USER_apps" "$hba"; then
    new="$(mktemp)"
    {
        echo "# Added by merkeb: the users of its databases log in over localhost with a password."
        echo "host all +RUN_USER_apps 127.0.0.1/32 md5"
        echo "host all +RUN_USER_apps ::1/128 md5"
        # Without the rule for every user that earlier versions added.
        awk '
            /^# Added by merkeb: apps connect over localhost with a password\.$/ { old = 2; next }
            old > 0 && /^host all all (127\.0\.0\.1\/32|::1\/128) md5$/ { old--; next }
            { old = 0; print }' "$hba"
    } > "$new"
    cat "$new" > "$hba"
    rm -f "$new"
    echo "SELECT pg_reload_conf()" | run_sql >/dev/null
fi
INSTALLER
    sed -i "s/RUN_USER/$RUN_USER/g" "$LIB/install-postgres"
    chown root:root "$LIB" "$LIB/install-postgres"
    chmod 755 "$LIB" "$LIB/install-postgres"

    cat > "$LIB/install-mysql" <<'INSTALLER'
#!/bin/sh
# Installs MariaDB, which serves merkeb's MySQL databases, and has it
# listen on this machine only. Written by the merkeb installer; run by the
# agent the first time a MySQL database is asked for.
set -eu
cd /
export DEBIAN_FRONTEND=noninteractive

server=""
for candidate in mariadbd mysqld /usr/sbin/mariadbd /usr/sbin/mysqld /usr/libexec/mariadbd /usr/libexec/mysqld; do
    if command -v "$candidate" >/dev/null 2>&1; then
        server="$candidate"
        break
    fi
done

fresh=no
if [ -n "$server" ]; then
    case "$("$server" --version 2>/dev/null || true)" in
        *MariaDB*) ;;
        *)
            echo "This server has another MySQL installed. merkeb makes its MySQL databases with MariaDB, and the two cannot be installed side by side. Remove the other MySQL, or use a server without it." >&2
            exit 1
            ;;
    esac
else
    if command -v apt-get >/dev/null 2>&1; then
        apt-get -o DPkg::Lock::Timeout=600 update >/dev/null 2>&1 || true
        apt-get -o DPkg::Lock::Timeout=600 install -y mariadb-server mariadb-client >/dev/null
        config=/etc/mysql/mariadb.conf.d/99-merkeb.cnf
    elif command -v dnf >/dev/null 2>&1; then
        dnf install -y mariadb-server mariadb >/dev/null
        config=/etc/my.cnf.d/merkeb.cnf
    elif command -v pacman >/dev/null 2>&1; then
        pacman -Sy --noconfirm --needed mariadb >/dev/null
        [ -d /var/lib/mysql/mysql ] \
            || mariadb-install-db --user=mysql --basedir=/usr --datadir=/var/lib/mysql >/dev/null
        config=/etc/my.cnf.d/merkeb.cnf
    else
        echo "MariaDB cannot be installed here: no apt-get, dnf or pacman" >&2
        exit 1
    fi
    # Noted, so that removing merkeb can remove it again.
    mkdir -p /etc/merkeb
    grep -qxF mariadb /etc/merkeb/installed 2>/dev/null || echo mariadb >> /etc/merkeb/installed
    # The databases are for the apps on this server: nothing outside it
    # has a way in. A MariaDB that was here before keeps its own setup.
    mkdir -p "$(dirname "$config")"
    printf '%s\n' "# Written by merkeb: its databases are for the apps on this server." \
        "[mysqld]" "bind-address = 127.0.0.1" > "$config"
    systemctl enable mariadb >/dev/null 2>&1 || true
    systemctl restart mariadb >/dev/null 2>&1 || true
    fresh=yes
fi
systemctl enable --now mariadb >/dev/null 2>&1 || true

run_sql() {
    if command -v mariadb >/dev/null 2>&1; then
        mariadb --batch --skip-column-names "$@"
    else
        mysql --batch --skip-column-names "$@"
    fi
}

tries=0
until echo "SELECT 1" | run_sql >/dev/null 2>&1; do
    tries=$((tries + 1))
    if [ "$tries" -ge 60 ]; then
        echo "MariaDB did not start, or does not let the system's administrator in without a password" >&2
        exit 1
    fi
    sleep 1
done

# Some systems set MariaDB up with users without a name, who log in
# without a password, and a database open to everybody. Neither is for a
# server that runs other people's apps.
if [ "$fresh" = "yes" ]; then
    printf '%s\n' "SELECT CONCAT('DROP USER IF EXISTS ''''@''', host, ''';') FROM mysql.user WHERE user = ''" \
        | run_sql | run_sql >/dev/null 2>&1 || true
    printf '%s\n' "DROP DATABASE IF EXISTS test; DELETE FROM mysql.db WHERE Db LIKE 'test%'; FLUSH PRIVILEGES" \
        | run_sql >/dev/null 2>&1 || true
fi
INSTALLER
    chown root:root "$LIB/install-mysql"
    chmod 755 "$LIB/install-mysql"

    cat > "$LIB/install-redis" <<'INSTALLER'
#!/bin/sh
# Installs the programs of Redis, which merkeb starts once for each Redis
# database, each on a port and with a password of its own. Where the
# system's packages have Valkey in the place of Redis, that is installed:
# it speaks the same protocol and keeps the same files. Written by the
# merkeb installer; run by the agent the first time a Redis database is
# asked for.
set -eu
cd /
export DEBIAN_FRONTEND=noninteractive

# One that is here already is used as it is, and what it runs is left be.
for program in redis-server valkey-server; do
    if command -v "$program" >/dev/null 2>&1; then
        exit 0
    fi
done

# What an earlier Redis left behind here is somebody's, and stays.
kept=""
for dir in /var/lib/redis /var/lib/valkey; do
    if [ -d "$dir" ] && [ -n "$(ls -A "$dir" 2>/dev/null)" ]; then
        kept="$kept $dir"
    fi
done

package=""
if command -v apt-get >/dev/null 2>&1; then
    apt-get -o DPkg::Lock::Timeout=600 update >/dev/null 2>&1 || true
    for candidate in redis-server valkey-server; do
        if apt-get -o DPkg::Lock::Timeout=600 install -y "$candidate" >/dev/null 2>&1; then
            package="$candidate"
            break
        fi
    done
elif command -v dnf >/dev/null 2>&1; then
    for candidate in valkey redis; do
        if dnf install -y "$candidate" >/dev/null 2>&1; then
            package="$candidate"
            break
        fi
    done
elif command -v pacman >/dev/null 2>&1; then
    for candidate in valkey redis; do
        if pacman -Sy --noconfirm --needed "$candidate" >/dev/null 2>&1; then
            package="$candidate"
            break
        fi
    done
else
    echo "Redis cannot be installed here: no apt-get, dnf or pacman" >&2
    exit 1
fi
if [ -z "$package" ]; then
    echo "Neither Redis nor Valkey could be installed from this system's packages" >&2
    exit 1
fi

# Noted, so that removing merkeb can remove it again.
mkdir -p /etc/merkeb
grep -qxF redis /etc/merkeb/installed 2>/dev/null || echo redis >> /etc/merkeb/installed
grep -q '^redis-package ' /etc/merkeb/installed 2>/dev/null \
    || echo "redis-package $package" >> /etc/merkeb/installed

# Some systems start one for everybody as soon as it is installed: open to
# every program on this machine, with no password. merkeb's are others.
for service in redis-server redis valkey-server valkey; do
    systemctl disable --now "$service" >/dev/null 2>&1 || true
done
# What that one wrote on its way out is a snapshot of nothing.
for dir in /var/lib/redis /var/lib/valkey; do
    case " $kept " in
        *" $dir "*) continue ;;
    esac
    if [ -d "$dir" ]; then
        find "$dir" -mindepth 1 -delete 2>/dev/null || true
    fi
done
INSTALLER
    chown root:root "$LIB/install-redis"
    chmod 755 "$LIB/install-redis"

    cat > "$LIB/install-mongodb" <<'INSTALLER'
#!/bin/bash
# Installs MongoDB for merkeb's MongoDB databases: the server, its dump
# and restore tools and its shell, from MongoDB's own downloads, each
# checked against the checksum written here. They are kept apart from
# anything else on this machine, under /usr/local/lib/merkeb/mongodb, and
# run as a service and a user of their own that listens on this machine
# only and lets nobody in without a password. Written by the merkeb
# installer; run by the agent the first time a MongoDB database is asked
# for, and again when merkeb is upgraded.
set -eu
cd /
export DEBIAN_FRONTEND=noninteractive

SERVER=9.0.9
TOOLS=100.20.1
SHELL_VERSION=2.14.4
HOME_DIR=/usr/local/lib/merkeb/mongodb
STATE_DIR=/var/lib/merkeb/mongodb
DATA_DIR=$STATE_DIR/data
KEY=$STATE_DIR/key
SETTINGS=/etc/merkeb/mongodb
UNIT=/etc/systemd/system/merkeb-mongodb.service
RUN_AS=merkeb-mongodb

fail() { echo "$*" >&2; exit 1; }

case "$(uname -m)" in
    x86_64) arch=x86_64; tools_arch=x86_64; shell_arch=x64 ;;
    aarch64 | arm64) arch=aarch64; tools_arch=arm64; shell_arch=arm64 ;;
    *) fail "MongoDB has no build for this kind of processor ($(uname -m))" ;;
esac

# MongoDB builds for some systems by name. Others run the build of the
# system they are closest to.
id=""; like=""; release=""
if [ -r /etc/os-release ]; then
    # shellcheck disable=SC1091
    id="$(. /etc/os-release; echo "${ID:-}")"
    # shellcheck disable=SC1091
    like="$(. /etc/os-release; echo "${ID_LIKE:-}")"
    # shellcheck disable=SC1091
    release="$(. /etc/os-release; echo "${VERSION_ID:-}")"
fi
major="${release%%.*}"
case "$major" in '' | *[!0-9]*) major=0 ;; esac
target=""
case " $id $like " in
    *" ubuntu "*)
        if [ "$id" != "ubuntu" ] || [ "$major" -lt 24 ]; then target=ubuntu2204
        elif [ "$major" -lt 26 ]; then target=ubuntu2404
        else target=ubuntu2604
        fi
        ;;
    *" debian "*)
        # For arm, MongoDB builds for Ubuntu only: the one as old as this.
        if [ "$id" != "debian" ] || [ "$major" -lt 13 ]; then
            target=debian12; [ "$arch" = "x86_64" ] || target=ubuntu2204
        else
            target=debian13; [ "$arch" = "x86_64" ] || target=ubuntu2404
        fi
        ;;
    *" fedora "*| *" rhel "* | *" centos "*)
        if [ "$id" = "fedora" ] || [ "$major" -ge 10 ]; then target=rhel10
        elif [ "$major" -ge 9 ]; then target=rhel93
        else target=rhel8
        fi
        ;;
    *" arch "*) target=ubuntu2404 ;;
esac
[ -n "$target" ] || fail "MongoDB has no build for this system (${id:-unknown} ${release})"

tools_target="$target"
[ "$target" != "rhel8" ] || tools_target=rhel88
case "$target" in rhel*) [ "$tools_arch" != "arm64" ] || tools_arch=aarch64 ;; esac

server_sum=""; tools_sum=""; shell_sum=""
case "$target-$arch" in
    ubuntu2204-x86_64) server_sum=e7a4e090f012b2d9f44c4c9f5f035100e1833ea4aa0f2bf5419b52b335cb052c ;;
    ubuntu2204-aarch64) server_sum=54e97fc3de99b2d89e1221d44fe4113b223e30931dd5dc791e5ace9dd3b28083 ;;
    ubuntu2404-x86_64) server_sum=4014a778b3d8a9cbfa10d442309e81fc595abd924ddeb65e55a7e7b0db4ede59 ;;
    ubuntu2404-aarch64) server_sum=cd364c518e463a7b13946fbf87384e0dff386a3d94a689661b48aeeb97b70071 ;;
    ubuntu2604-x86_64) server_sum=423da0b5c1d434e242a3f13baaacd21bacb3b636380ea8ddfb5a45eea2c99088 ;;
    ubuntu2604-aarch64) server_sum=cf9404d5779483ba59fd2e42ce3a322e51f52e3436de584b9168a0238631d56f ;;
    debian12-x86_64) server_sum=8a038204c82d1c9f454b9fb0a22ce1be73450394fb9405c20c7e73c4a04501fd ;;
    debian13-x86_64) server_sum=79541c7d62c0ad933fa9ee70d61a2bc80c273cdc7a3bd096c1ce7b5f358a0872 ;;
    rhel8-x86_64) server_sum=0e247502080fcd6aa6af11b512aca8760fc75f7d4f0ac7df12b22bafc425d0cc ;;
    rhel8-aarch64) server_sum=6175bbb5809a4777d3a025b327a84feac18ddbf5496be9818b2870da895c7210 ;;
    rhel93-x86_64) server_sum=e4316d6e8173fd8a63b57d9b0c3e46833a6cf05b09f2a7c4861dd062ddb87f09 ;;
    rhel93-aarch64) server_sum=b151371ac429f6e96570a02507a76b51c1c772687c47dd2d0ece6b9472caf4e8 ;;
    rhel10-x86_64) server_sum=4cf1ae5d3ca0ae42f0a28601450ca88dfe67e7d3d8986e067e11899171525845 ;;
    rhel10-aarch64) server_sum=334611dee856a2869b28cd297e75acc4fc9f7862b07b4c19b64b762cc56d1744 ;;
esac
case "$tools_target-$tools_arch" in
    ubuntu2204-x86_64) tools_sum=2d56bb351383f7a42ffb866666631da8b7bcd82503b273e0c16d3be201ad12c1 ;;
    ubuntu2204-arm64) tools_sum=02e492384155af7d0623148668bc9eaf228529c32555e33d450b3ec18c8dcdd0 ;;
    ubuntu2404-x86_64) tools_sum=20f43dcaa37f5a4841ac5a91da685a488a5ebbd81113c018e25a6b544cc350ea ;;
    ubuntu2404-arm64) tools_sum=7644e12e351bceea542921e60769e3ed658fc770dc09eed07bc5cc2a1ca2ca41 ;;
    ubuntu2604-x86_64) tools_sum=5ff5b95a8acf653e8236d043cc168351faa56bb6f577ecf507531065ef11bac0 ;;
    ubuntu2604-arm64) tools_sum=97f444222cbaf7bac2fd120fd2da939507aded712f55efc8941a3080f8d67985 ;;
    debian12-x86_64) tools_sum=8f25dcd1d769560fae1b5e724dc0c5eba54f2410dd293a9bab62be055507e521 ;;
    debian13-x86_64) tools_sum=5a74b5bebfe1421f338a25ecd80f8e6173f6d47241ea243564b0a1c9f2278b3b ;;
    rhel88-x86_64) tools_sum=69de03f21d1c5db46b7082dd7929086d8b53ab3e3294b7c7c49402681a5e49f0 ;;
    rhel88-aarch64) tools_sum=9e7a40f25e801b54da7be81a00791605293a54ac13cdbf717115b2de235bc23e ;;
    rhel93-x86_64) tools_sum=8f87c72d896323d203cfc4355a7f8add274c16baf53aeea1de3882b77fb8603f ;;
    rhel93-aarch64) tools_sum=6b121158b8a3a57a2c4f972d07d9501c7457450d7f281cb627fb0b2ba95f2ccf ;;
    rhel10-x86_64) tools_sum=8936fac8b721ca5e91c1408ed63d36c89c413c4247ca53b72f817be8b34c3903 ;;
    rhel10-aarch64) tools_sum=6bb51a1f0af4d7b69318ee3bddf9f73d7611105cd8014eab703bacb83cec290d ;;
esac
case "$shell_arch" in
    x64) shell_sum=1af802ab2bc0230487001d1920fd7ef36bce7088812958e24e84d2b42e36c81d ;;
    arm64) shell_sum=1709414191eee59c0066f8b343db25bc342978ba5bff141ce2d77f3d8e0a49bb ;;
esac
[ -n "$server_sum" ] && [ -n "$tools_sum" ] && [ -n "$shell_sum" ] \
    || fail "MongoDB has no build for this system ($target on $arch)"

wanted="$SERVER $TOOLS $SHELL_VERSION"
have="$(cat "$HOME_DIR/version" 2>/dev/null || true)"
fresh=no
if [ "$have" != "$wanted" ] || [ ! -x "$HOME_DIR/bin/mongod" ] || [ ! -x "$HOME_DIR/bin/mongosh" ] \
    || [ ! -x "$HOME_DIR/bin/mongodump" ] || [ ! -x "$HOME_DIR/bin/mongorestore" ]; then
    # The files of one release line are not for the server of another:
    # going from one to the next is a step to take with care, by hand.
    if [ -n "$have" ] && [ -d "$DATA_DIR/journal" ]; then
        old="${have%% *}"; new="$SERVER"
        [ "${old%.*}" = "${new%.*}" ] \
            || fail "This server's MongoDB is ${old}, and this merkeb brings ${new}. Going from one release line to the next is not done by itself."
    fi

    # What the programs need from the system. Most of it is there already.
    if command -v apt-get >/dev/null 2>&1; then
        apt-get -o DPkg::Lock::Timeout=600 update >/dev/null 2>&1 || true
        apt-get -o DPkg::Lock::Timeout=600 install -y curl ca-certificates tar gzip libcurl4 >/dev/null 2>&1 || true
    elif command -v dnf >/dev/null 2>&1; then
        command -v curl >/dev/null 2>&1 || dnf install -y curl >/dev/null 2>&1 || true
        dnf install -y tar gzip libcurl openssl-libs xz-libs >/dev/null 2>&1 || true
    elif command -v pacman >/dev/null 2>&1; then
        pacman -Sy --noconfirm --needed curl tar gzip openssl xz >/dev/null 2>&1 || true
    fi
    for program in curl tar gzip sha256sum; do
        command -v "$program" >/dev/null 2>&1 || fail "MongoDB cannot be installed here: there is no $program"
    done

    work="$(mktemp -d)"
    trap 'rm -rf "$work"' EXIT
    # fetch <address> <checksum> <name>: download, check, unpack.
    fetch() {
        curl -fsSL --retry 3 --retry-delay 2 "$1" -o "$work/$3.tgz" \
            || fail "Could not download $1"
        echo "$2  $work/$3.tgz" | sha256sum -c - >/dev/null 2>&1 \
            || fail "The download of $1 is not the file merkeb expects (its checksum differs). Nothing was installed."
        mkdir -p "$work/$3"
        tar -xzf "$work/$3.tgz" -C "$work/$3"
    }
    fetch "https://fastdl.mongodb.org/linux/mongodb-linux-$arch-$target-$SERVER.tgz" "$server_sum" server
    fetch "https://fastdl.mongodb.org/tools/db/mongodb-database-tools-$tools_target-$tools_arch-$TOOLS.tgz" "$tools_sum" tools
    fetch "https://downloads.mongodb.com/compass/mongosh-$SHELL_VERSION-linux-$shell_arch.tgz" "$shell_sum" shell
    mkdir -p "$work/bin"
    for pair in server:mongod tools:mongodump tools:mongorestore shell:mongosh; do
        found="$(find "$work/${pair%%:*}" -type f -name "${pair##*:}" | head -n 1)"
        [ -n "$found" ] || fail "The MongoDB download has no ${pair##*:} in it"
        install -m 755 "$found" "$work/bin/${pair##*:}"
    done

    # They have to run here before they take the place of anything. A
    # system that has moved on from a library they were built with still
    # has it in a package of its own: found by the name of the file.
    if command -v dnf >/dev/null 2>&1; then
        for program in mongod mongodump mongorestore; do
            for _ in 1 2 3 4 5; do
                missing="$("$work/bin/$program" --version 2>&1 | sed -n 's/.*error while loading shared libraries: \([^:]*\):.*/\1/p' | head -n 1)"
                [ -n "$missing" ] || break
                dnf install -y "$missing()(64bit)" >/dev/null 2>&1 || break
            done
        done
    fi
    status=0
    said="$("$work/bin/mongod" --version 2>&1)" || status=$?
    if [ "$status" = "132" ]; then
        fail "This server's processor is too old for MongoDB, which needs AVX on Intel and AMD, and ARMv8.2 on ARM."
    elif [ "$status" != "0" ]; then
        fail "MongoDB does not run on this system: $(printf '%s' "$said" | tail -n 3 | tr '\n' ' ')"
    fi
    for program in mongosh mongodump mongorestore; do
        "$work/bin/$program" --version >/dev/null 2>&1 \
            || fail "MongoDB's $program does not run on this system: $("$work/bin/$program" --version 2>&1 | tail -n 2 | tr '\n' ' ')"
    done

    systemctl stop merkeb-mongodb >/dev/null 2>&1 || true
    mkdir -p "$HOME_DIR/bin"
    for program in mongod mongosh mongodump mongorestore; do
        install -m 755 -o root -g root "$work/bin/$program" "$HOME_DIR/bin/$program.new"
        mv -f "$HOME_DIR/bin/$program.new" "$HOME_DIR/bin/$program"
    done
    echo "$wanted" > "$HOME_DIR/version"
    chown -R root:root "$HOME_DIR"
    chmod 755 "$HOME_DIR" "$HOME_DIR/bin"
    fresh=yes
fi

# Noted, so that removing merkeb can remove it again.
mkdir -p /etc/merkeb
grep -qxF mongodb /etc/merkeb/installed 2>/dev/null || echo mongodb >> /etc/merkeb/installed

getent passwd "$RUN_AS" >/dev/null 2>&1 \
    || useradd --system --user-group --no-create-home --home-dir "$DATA_DIR" --shell /usr/sbin/nologin "$RUN_AS"
mkdir -p "$DATA_DIR"
# It runs as a replica set of one member, which is what gives apps
# transactions and change streams. A member proves itself with this key.
if [ ! -s "$KEY" ]; then
    umask 077
    head -c 96 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$KEY"
    umask 022
fi
# Its files are its own, also when the user was made anew.
chown -R "$RUN_AS:$RUN_AS" "$STATE_DIR"
chmod 700 "$STATE_DIR" "$DATA_DIR"
chmod 400 "$KEY"

setting() { sed -n "s/^$1=//p" "$SETTINGS" 2>/dev/null | head -n 1; }
port="$(setting port)"
password="$(setting password)"
if [ -z "$port" ]; then
    # The usual port when nothing has it: a MongoDB of somebody's own does.
    for candidate in 27017 $(seq 27018 27099); do
        if ! (exec 3<>"/dev/tcp/127.0.0.1/$candidate") 2>/dev/null; then
            port="$candidate"
            break
        fi
    done
    [ -n "$port" ] || fail "No free port for MongoDB between 27017 and 27099"
fi
if [ -z "$password" ]; then
    password="$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')"
fi
umask 077
printf 'port=%s\npassword=%s\n' "$port" "$password" > "$SETTINGS.new"
chown root:root "$SETTINGS.new"
chmod 600 "$SETTINGS.new"
mv -f "$SETTINGS.new" "$SETTINGS"
umask 022

# A quarter of the memory for what it keeps at hand, and never less than
# it needs: apps live on this machine too.
cache="$(awk '/^MemTotal:/ { gb = $2 / 1048576 * 0.25; if (gb < 0.25) gb = 0.25; printf "%.2f", gb }' /proc/meminfo)"
unit="# Written by merkeb. Changes made here are lost.
[Unit]
Description=MongoDB for the databases merkeb makes
After=network.target
StartLimitIntervalSec=0

[Service]
ExecStart=/bin/sh -c 'exec $HOME_DIR/bin/mongod --dbpath $DATA_DIR --bind_ip 127.0.0.1 --port $port --replSet merkeb --keyFile $KEY --oplogSize 990 --nounixsocket --wiredTigerCacheSizeGB ${cache:-0.25}'
User=$RUN_AS
Group=$RUN_AS
Restart=always
RestartSec=2
TimeoutStopSec=120
LimitNOFILE=64000
LimitNPROC=64000
NoNewPrivileges=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectSystem=strict
ProtectHome=yes
ReadWritePaths=$DATA_DIR

[Install]
WantedBy=multi-user.target"
if [ "$(cat "$UNIT" 2>/dev/null || true)" != "$unit" ]; then
    printf '%s\n' "$unit" > "$UNIT"
    systemctl daemon-reload
    fresh=yes
fi
systemctl enable merkeb-mongodb >/dev/null 2>&1 || true
if [ "$fresh" = "yes" ]; then
    systemctl restart merkeb-mongodb
else
    systemctl start merkeb-mongodb
fi

# ask <script>: run it in the shell, logged in as nobody. The password
# is handed over in the environment, never on a command line.
ask() {
    MERKEB_PASSWORD="$password" MERKEB_PORT="$port" "$HOME_DIR/bin/mongosh" --quiet --norc --host 127.0.0.1 --port "$port" --eval "$1" 2>&1
}
up=no
for _ in $(seq 1 120); do
    if ask 'db.runCommand({ ping: 1 }).ok' >/dev/null 2>&1; then
        up=yes
        break
    fi
    sleep 1
done
[ "$up" = "yes" ] \
    || fail "MongoDB does not start: $(journalctl -u merkeb-mongodb -n 5 --no-pager -o cat 2>/dev/null | tr '\n' ' ')"

# The one user that may do everything is merkeb's. Until it exists, and
# only from this machine, MongoDB lets it be made without a login.
login='new Mongo("mongodb://merkeb:" + process.env.MERKEB_PASSWORD + "@127.0.0.1:" + process.env.MERKEB_PORT + "/admin").getDB("admin").runCommand({ ping: 1 }).ok'
if ! ask "$login" >/dev/null 2>&1; then
    ask 'rs.initiate({ _id: "merkeb", members: [{ _id: 0, host: "127.0.0.1:" + process.env.MERKEB_PORT }] })' >/dev/null 2>&1 || true
    for _ in $(seq 1 60); do
        [ "$(ask 'print(db.hello().isWritablePrimary)' 2>/dev/null | tail -n 1)" != "true" ] || break
        sleep 1
    done
    ask 'db.getSiblingDB("admin").createUser({ user: "merkeb", pwd: process.env.MERKEB_PASSWORD, roles: ["root"] })' >/dev/null 2>&1 || true
    ask "$login" >/dev/null 2>&1 \
        || fail "MongoDB's own user could not be made: $(ask "$login" | tail -n 2 | tr '\n' ' ')"
fi
# After a restart it takes a moment to be the member that takes writes.
for _ in $(seq 1 60); do
    [ "$(ask 'print(db.hello().isWritablePrimary)' 2>/dev/null | tail -n 1)" != "true" ] || break
    sleep 1
done
INSTALLER
    chown root:root "$LIB/install-mongodb"
    chmod 755 "$LIB/install-mongodb"

    cat > "$LIB/install-containers" <<'INSTALLER'
#!/bin/sh
# Installs Podman, which builds a Dockerfile and runs the container of an
# app that is deployed from one, and sets up a store of merkeb's own for
# the images, apart from the containers of anybody else on this server.
# Written by the merkeb installer; run by the agent the first time an app
# with a Dockerfile is deployed.
set -eu
cd /
export DEBIAN_FRONTEND=noninteractive
export HOME=/root

STORE=/var/lib/merkeb/containers
RUN=/run/merkeb/containers
SETTINGS=/etc/merkeb/containers
fail() { echo "$*" >&2; exit 1; }

# One that is here already is used as it is.
if ! command -v podman >/dev/null 2>&1; then
    if command -v apt-get >/dev/null 2>&1; then
        apt-get -o DPkg::Lock::Timeout=600 update >/dev/null 2>&1 || true
        apt-get -o DPkg::Lock::Timeout=600 install -y podman >/dev/null 2>&1 \
            || fail "Podman could not be installed: apt-get install podman failed"
    elif command -v dnf >/dev/null 2>&1; then
        dnf install -y podman >/dev/null 2>&1 \
            || fail "Podman could not be installed: dnf install podman failed"
    elif command -v pacman >/dev/null 2>&1; then
        pacman -Sy --noconfirm --needed podman >/dev/null 2>&1 \
            || fail "Podman could not be installed: pacman -S podman failed"
    else
        fail "Podman cannot be installed here: no apt-get, dnf or pacman"
    fi
    command -v podman >/dev/null 2>&1 || fail "Podman was installed, but there is no podman to run"
    # Noted, so that removing merkeb can remove it again.
    mkdir -p /etc/merkeb
    grep -qxF podman /etc/merkeb/installed 2>/dev/null || echo podman >> /etc/merkeb/installed
fi

# The first process of every container: it passes a stop on to the app,
# which as the first process itself would sit out one it does not handle.
find_init() {
    for candidate in /usr/libexec/podman/catatonit /usr/lib/podman/catatonit \
        /usr/local/libexec/podman/catatonit /usr/local/lib/podman/catatonit \
        /usr/bin/catatonit /usr/sbin/catatonit; do
        if [ -x "$candidate" ]; then
            echo "$candidate"
            return 0
        fi
    done
    command -v catatonit 2>/dev/null || true
}
init="$(find_init)"
if [ -z "$init" ]; then
    if command -v apt-get >/dev/null 2>&1; then
        apt-get -o DPkg::Lock::Timeout=600 update >/dev/null 2>&1 || true
        apt-get -o DPkg::Lock::Timeout=600 install -y catatonit >/dev/null 2>&1 || true
    elif command -v dnf >/dev/null 2>&1; then
        dnf install -y catatonit >/dev/null 2>&1 || true
    elif command -v pacman >/dev/null 2>&1; then
        pacman -Sy --noconfirm --needed catatonit >/dev/null 2>&1 || true
    fi
    init="$(find_init)"
    if [ -n "$init" ]; then
        grep -qxF catatonit /etc/merkeb/installed 2>/dev/null || echo catatonit >> /etc/merkeb/installed
    fi
fi

# An image named without a registry is looked for where Docker looks.
mkdir -p /etc/merkeb
cat > /etc/merkeb/registries.conf <<'CONF'
unqualified-search-registries = ["docker.io"]
short-name-mode = "permissive"
CONF
chmod 644 /etc/merkeb/registries.conf

fresh=no
[ -d "$STORE/storage" ] || fresh=yes
mkdir -p "$STORE"
chmod 711 "$STORE"
# Where SELinux decides, the store is told to be what Podman's own is.
if command -v selinuxenabled >/dev/null 2>&1 && selinuxenabled; then
    if ! command -v semanage >/dev/null 2>&1 && command -v dnf >/dev/null 2>&1; then
        dnf install -y policycoreutils-python-utils >/dev/null 2>&1 || true
    fi
    if command -v semanage >/dev/null 2>&1; then
        semanage fcontext -a -e /var/lib/containers "$STORE" >/dev/null 2>&1 || true
    fi
    restorecon -R "$STORE" >/dev/null 2>&1 || true
fi

# How the layers of an image are kept: on top of each other where the
# disk allows it, as whole copies where it does not (a server that is
# itself a container, mostly).
probe() {
    podman --root "$STORE/storage" --runroot "$RUN" --tmpdir "$RUN/libpod" \
        --storage-driver "$1" info 2>&1
}
driver="$(sed -n 's/^driver=//p' "$SETTINGS" 2>/dev/null | head -n 1)"
if [ -n "$driver" ]; then
    said="$(probe "$driver")" \
        || fail "Podman cannot open merkeb's store of images: $(echo "$said" | tail -n 2 | tr '\n' ' ')"
else
    said=""
    for candidate in overlay vfs; do
        if said="$(probe "$candidate")"; then
            driver="$candidate"
            break
        fi
        # Nothing was in it yet: the next way starts from nothing too.
        if [ "$fresh" = "yes" ]; then
            rm -rf "$STORE/storage" "$RUN"
        fi
    done
    [ -n "$driver" ] \
        || fail "Podman does not work on this server: $(echo "$said" | tail -n 2 | tr '\n' ' ')"
fi

umask 022
cat > "$SETTINGS.new" <<CONF
root=$STORE/storage
run=$RUN
driver=$driver
init=$init
CONF
mv -f "$SETTINGS.new" "$SETTINGS"
INSTALLER
    chown root:root "$LIB/install-containers"
    chmod 755 "$LIB/install-containers"

    # The agent used to be let run that script through sudo. It is root now.
    rm -f /etc/sudoers.d/merkeb-databases

    # A PostgreSQL merkeb already uses: bring it in line with the above.
    if command -v psql >/dev/null 2>&1 \
        && [ "$(runuser -u postgres -- sh -c "psql -X -q -tA -c \"SELECT 1 FROM pg_roles WHERE rolname = '$RUN_USER'\"" 2>/dev/null)" = "1" ]; then
        "$LIB/install-postgres" || warn "the PostgreSQL on this server could not be brought up to date; databases keep working as before."
    fi
}

# Hand what an agent that ran as `merkeb` left behind to root. The agent
# gives each app's own files to the app's user when it starts it.
secure_agent_data() {
    mkdir -p "$DATA/agent/apps"
    # Download caches from when every app's build shared one home
    # directory. Each app has its own now.
    rm -rf "$DATA/.cache" "$DATA/.npm"
    chown root:root "$DATA/agent" "$DATA/agent/apps"
    chmod 711 "$DATA/agent" "$DATA/agent/apps"
    local entry
    for entry in "$DATA/agent"/* "$DATA/agent"/.[!.]*; do
        [ -e "$entry" ] || continue
        case "$entry" in
            "$DATA/agent/apps") ;;
            # Programs every app runs: readable by all, changed by root only.
            *) chown -R root:root "$entry" ;;
        esac
    done
    for entry in "$DATA/agent/apps"/*; do
        [ -d "$entry" ] || continue
        # One from before apps had users of their own: closed until the
        # agent opens it to the app's user. The others are in use as they are.
        [ "$(stat -c %U "$entry")" = "$RUN_USER" ] || continue
        chown root:root "$entry"
        chmod 700 "$entry"
    done
}

write_agent_unit() {
    # The agent is root: it starts every app as a user of its own. Apps are
    # not part of this service. They run in units of their own, so stopping
    # or upgrading the agent leaves them running, and one app running out
    # of memory takes down neither the agent nor the others.
    cat > /etc/systemd/system/merkeb-agent.service <<EOF
[Unit]
Description=merkeb agent (runs deployed apps)
After=network-online.target merkebd.service
Wants=network-online.target

[Service]
WorkingDirectory=$DATA/agent
Environment=HOME=$DATA/agent
Environment=PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=$PREFIX/merkeb-agent --config $ETC/agent.toml
Restart=always
RestartSec=2
KillMode=mixed
TimeoutStopSec=45
OOMPolicy=continue
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
EOF
}

start_agent() {
    systemctl daemon-reload
    systemctl enable --quiet merkeb-agent
    systemctl restart merkeb-agent
    # One that cannot read its configuration or reach nothing at all ends
    # within moments and is started again by systemd, over and over.
    local checks=0
    while [ "$checks" -lt 4 ]; do
        sleep 1
        systemctl is-active --quiet merkeb-agent || return 1
        checks=$((checks + 1))
    done
}

install_agent() {
    [ -n "$SERVER_URL" ] || fail "SERVER_URL is required for the agent"
    [ -n "$API_KEY" ] || fail "API_KEY is required for the agent"
    ensure_user
    install_binaries merkeb-agent
    ensure_swap
    ensure_build_tools
    ensure_database_installer
    secure_agent_data

    PROXY_LINES=""
    if [ "$WITH_PROXY" = "yes" ]; then
        setup_proxy || PROXY_LINES=""
    fi

    local ca_line=""
    if [ -n "$CA_CERT" ]; then
        printf '%s\n' "$CA_CERT" > "$ETC/ca.crt"
        chmod 644 "$ETC/ca.crt"
        ca_line="ca_cert = \"$ETC/ca.crt\""
    fi

    # The key in here lets its holder act as this server.
    (
        umask 077
        cat > "$ETC/agent.toml.new" <<EOF
# Written by the merkeb installer.
server = "$SERVER_URL"
api_key = "$API_KEY"
data_dir = "$DATA/agent"
$ca_line
$PROXY_LINES
EOF
    )
    chown root:root "$ETC/agent.toml.new"
    chmod 600 "$ETC/agent.toml.new"
    mv -f "$ETC/agent.toml.new" "$ETC/agent.toml"

    write_agent_unit
    if ! start_agent; then
        journalctl -u merkeb-agent -n 20 --no-pager >&2 || true
        fail "the agent did not start"
    fi
    say "The agent is running"
}

# ── Upgrading ──────────────────────────────────────────────────────────────

upgrade_control() {
    local port copy="$DATA/server/before-upgrade"
    port="$(sed -n 's/^MERKEB_BIND=.*:\([0-9]*\)$/\1/p' "$ETC/merkebd.env")"
    [ -n "$port" ] || fail "$ETC/merkebd.env does not say which port merkebd listens on"

    # A new version may change how its data is stored. Keep a copy from
    # just before, taken while nothing writes to it.
    systemctl stop merkebd
    rm -rf "$copy"
    mkdir -p "$copy"
    cp -p "$DATA/server"/merkeb.db* "$copy/" 2>/dev/null || true
    # A server from before setup tokens gets one, so that nothing running
    # on the machine can make the first account in its place.
    if ! grep -q '^MERKEB_SETUP_TOKEN=.' "$ETC/merkebd.env"; then
        echo "MERKEB_SETUP_TOKEN=$(new_setup_token)" >> "$ETC/merkebd.env"
    fi
    write_control_unit
    open_ports "$port"

    systemctl daemon-reload
    systemctl start merkebd || true
    if wait_for_port "$port"; then
        say "Upgraded merkebd"
        return 0
    fi

    journalctl -u merkebd -n 20 --no-pager >&2 || true
    warn "the new merkebd did not start. Going back to the version that was running."
    systemctl stop merkebd || true
    if restore_binary merkebd; then
        rm -f "$DATA/server"/merkeb.db*
        cp -p "$copy"/merkeb.db* "$DATA/server/" 2>/dev/null || true
        chown -R "$RUN_USER:$RUN_USER" "$DATA/server"
        systemctl start merkebd || true
        if wait_for_port "$port"; then
            fail "the upgrade was undone: merkebd runs the earlier version again, with its data as it was"
        fi
    fi
    fail "merkebd does not start, with the new version or the earlier one. See 'journalctl -u merkebd'."
}

upgrade_agent() {
    ensure_user
    ensure_build_tools
    ensure_database_installer
    # A MongoDB that merkeb runs here is brought to the release this
    # merkeb comes with.
    if [ -e "$ETC/mongodb" ]; then
        "$LIB/install-mongodb" || warn "MongoDB could not be brought up to date; it runs as it was"
    fi
    secure_agent_data

    # A server that serves app domains: the same care for Caddy as a new one.
    if grep -q '^caddy_dir' "$ETC/agent.toml" 2>/dev/null; then
        PROXY_LINES=""
        if setup_proxy && [ -n "$PROXY_LINES" ]; then
            grep -Ev '^(caddy_dir|caddy_reload)[[:space:]]*=' "$ETC/agent.toml" > "$ETC/agent.toml.new"
            printf '%s\n' "$PROXY_LINES" >> "$ETC/agent.toml.new"
            mv -f "$ETC/agent.toml.new" "$ETC/agent.toml"
        fi
    fi
    chown root:root "$ETC/agent.toml"
    chmod 600 "$ETC/agent.toml"

    write_agent_unit
    if start_agent; then
        say "Upgraded the agent"
        return 0
    fi
    journalctl -u merkeb-agent -n 20 --no-pager >&2 || true
    warn "the new agent did not start. Going back to the version that was running."
    if restore_binary merkeb-agent && start_agent; then
        fail "the upgrade of the agent was undone: it runs the earlier version again"
    fi
    fail "the agent does not start, with the new version or the earlier one. See 'journalctl -u merkeb-agent'."
}

# Replace the binaries of whatever is installed here and bring its services,
# directories and permissions in line with this version.
upgrade() {
    local control=no agent=no names=()
    [ ! -f /etc/systemd/system/merkebd.service ] || { control=yes; names+=(merkebd); }
    [ ! -f /etc/systemd/system/merkeb-agent.service ] || { agent=yes; names+=(merkeb-agent); }
    [ "${#names[@]}" -gt 0 ] || fail "merkeb is not installed on this server"

    # All of them before the upload directory is removed.
    install_binaries "${names[@]}"
    [ "$control" = "no" ] || upgrade_control
    [ "$agent" = "no" ] || upgrade_agent
}

# ── Taking merkeb off a server ─────────────────────────────────────────────

# Run SQL as the PostgreSQL superuser; quiet when there is no PostgreSQL.
pg() { runuser -u postgres -- sh -c "psql -X -q -tA -v ON_ERROR_STOP=1" 2>/dev/null; }

# The databases and users merkeb made carry its stamp: those go, and
# nothing else in a PostgreSQL that may hold other people's data.
remove_databases() {
    command -v psql >/dev/null 2>&1 || return 0
    echo "SELECT 1" | pg >/dev/null || return 0
    local name hba new others
    while IFS= read -r name; do
        [ -n "$name" ] || continue
        echo "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '$name'" | pg >/dev/null || true
        if echo "DROP DATABASE IF EXISTS \"$name\"" | pg; then
            say "Removed the database $name"
        else
            LEFT+=("the PostgreSQL database $name, which could not be dropped")
        fi
    done < <(echo "SELECT d.datname FROM pg_database d JOIN pg_shdescription s ON s.objoid = d.oid AND s.classoid = 'pg_database'::regclass WHERE s.description LIKE 'merkeb:%'" | pg)
    while IFS= read -r name; do
        [ -n "$name" ] || continue
        echo "DROP ROLE IF EXISTS \"$name\"" | pg \
            || LEFT+=("the PostgreSQL user $name, which still owns something")
    done < <(echo "SELECT r.rolname FROM pg_roles r JOIN pg_shdescription s ON s.objoid = r.oid AND s.classoid = 'pg_authid'::regclass WHERE s.description LIKE 'merkeb:%'" | pg)
    for name in "${RUN_USER}_apps" "$RUN_USER"; do
        echo "DROP ROLE IF EXISTS \"$name\"" | pg \
            || LEFT+=("the PostgreSQL role $name, which still owns something")
    done

    hba="$(echo "SHOW hba_file" | pg || true)"
    if [ -f "$hba" ] && grep -qF "+${RUN_USER}_apps" "$hba"; then
        new="$(mktemp)"
        grep -vF -e "+${RUN_USER}_apps" \
            -e "# Added by merkeb: the users of its databases log in over localhost with a password." \
            "$hba" > "$new" || true
        cat "$new" > "$hba"
        rm -f "$new"
        echo "SELECT pg_reload_conf()" | pg >/dev/null || true
    fi

    # PostgreSQL itself goes only when merkeb brought it and nothing else
    # has come to live in it.
    others="$(echo "SELECT count(*) FROM pg_database WHERE NOT datistemplate AND datname <> 'postgres'" | pg || echo 1)"
    if was_installed postgresql && [ "$others" = "0" ]; then
        say "Removing PostgreSQL, which merkeb installed and nothing else uses"
        systemctl disable --now postgresql >/dev/null 2>&1 || true
        if command -v apt-get >/dev/null; then
            DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 purge -y \
                'postgresql*' >/dev/null 2>&1 \
                || LEFT+=("the PostgreSQL packages, which could not be removed: apt-get purge 'postgresql*'")
        elif command -v dnf >/dev/null; then
            dnf remove -y postgresql-server postgresql >/dev/null 2>&1 \
                || LEFT+=("the PostgreSQL packages, which could not be removed: dnf remove postgresql-server")
        elif command -v pacman >/dev/null; then
            pacman -Rns --noconfirm postgresql >/dev/null 2>&1 \
                || LEFT+=("the PostgreSQL package, which could not be removed: pacman -Rns postgresql")
        fi
    elif was_installed postgresql; then
        LEFT+=("PostgreSQL, which now holds $others database(s) that are not merkeb's")
    else
        LEFT+=("PostgreSQL, which is not known to have come with merkeb (remove it yourself if nothing else uses it)")
    fi
}

# Run SQL as MariaDB's administrator; quiet when there is no MariaDB.
my() {
    if command -v mariadb >/dev/null 2>&1; then
        mariadb --batch --skip-column-names 2>/dev/null
    elif command -v mysql >/dev/null 2>&1; then
        mysql --batch --skip-column-names 2>/dev/null
    else
        return 1
    fi
}

# The MySQL databases and users merkeb made are written down in a table
# of its own: those go, and nothing else in a MariaDB that may hold other
# people's data.
remove_mysql_databases() {
    echo "SELECT 1" | my >/dev/null || return 0
    local name host others used=no
    if [ "$(echo "SELECT COUNT(*) FROM information_schema.TABLES WHERE table_schema = 'merkeb' AND table_name = 'owned'" | my)" = "1" ]; then
        used=yes
        while IFS= read -r name; do
            [ -n "$name" ] || continue
            {
                echo "DROP DATABASE IF EXISTS \`${name}_mkb_new\`;"
                for host in localhost 127.0.0.1 ::1; do
                    echo "DROP USER IF EXISTS '${name}'@'${host}';"
                    echo "DROP USER IF EXISTS '${name}_mkb_load'@'${host}';"
                done
            } | my || true
            if echo "DROP DATABASE IF EXISTS \`${name}\`" | my; then
                say "Removed the MySQL database $name"
            else
                LEFT+=("the MySQL database $name, which could not be dropped")
            fi
        done < <(echo "SELECT name FROM merkeb.owned" | my)
        echo "DROP TABLE IF EXISTS merkeb.owned" | my || true
        # The database that held the table, unless something else moved in.
        if [ "$(echo "SELECT COUNT(*) FROM information_schema.TABLES WHERE table_schema = 'merkeb'" | my)" = "0" ]; then
            echo "DROP DATABASE IF EXISTS merkeb" | my || true
        fi
    fi

    # MariaDB itself goes only when merkeb brought it and nothing else has
    # come to live in it. `test` is what some systems make with it, empty.
    others="$(echo "SELECT COUNT(*) FROM information_schema.SCHEMATA s WHERE s.schema_name NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys') AND NOT (s.schema_name = 'test' AND NOT EXISTS (SELECT 1 FROM information_schema.TABLES t WHERE t.table_schema = 'test'))" | my || echo 1)"
    if was_installed mariadb && [ "$others" = "0" ]; then
        say "Removing MariaDB, which merkeb installed and nothing else uses"
        systemctl disable --now mariadb >/dev/null 2>&1 || true
        if command -v apt-get >/dev/null; then
            DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 purge -y \
                'mariadb-server*' 'mariadb-client*' mariadb-common >/dev/null 2>&1 \
                || LEFT+=("the MariaDB packages, which could not be removed: apt-get purge 'mariadb-*'")
            DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 autoremove -y >/dev/null 2>&1 || true
        elif command -v dnf >/dev/null; then
            dnf remove -y mariadb-server mariadb >/dev/null 2>&1 \
                || LEFT+=("the MariaDB packages, which could not be removed: dnf remove mariadb-server")
        elif command -v pacman >/dev/null; then
            pacman -Rns --noconfirm mariadb >/dev/null 2>&1 \
                || LEFT+=("the MariaDB package, which could not be removed: pacman -Rns mariadb")
        fi
        # What is left holds no database of anybody's.
        rm -rf /var/lib/mysql /etc/mysql/mariadb.conf.d/99-merkeb.cnf /etc/my.cnf.d/merkeb.cnf
        rmdir /etc/mysql/mariadb.conf.d /etc/mysql /etc/my.cnf.d 2>/dev/null || true
    elif was_installed mariadb; then
        LEFT+=("MariaDB, which now holds $others database(s) that are not merkeb's")
    elif [ "$used" = "yes" ]; then
        LEFT+=("MariaDB, which is not known to have come with merkeb (remove it yourself if nothing else uses it)")
    fi
}

# Every Redis database is a service of its own, and merkeb's to stop. The
# programs go when merkeb brought them and nothing else runs on them.
remove_redis() {
    local file unit service package found=no used=""
    for file in /etc/systemd/system/merkeb-redis-*.service; do
        [ -e "$file" ] || continue
        found=yes
        unit="$(basename "$file")"
        systemctl disable --now "$unit" >/dev/null 2>&1 || true
        rm -f "$file"
        systemctl reset-failed "$unit" >/dev/null 2>&1 || true
    done
    if [ "$found" = "yes" ]; then
        systemctl daemon-reload >/dev/null 2>&1 || true
        say "Stopped the Redis databases"
    fi
    if [ "$KEEP_DATA" = "yes" ]; then
        if [ "$found" = "yes" ]; then
            LEFT+=("the Redis databases of the apps, stopped: setting merkeb up again starts them (kept: --keep-data)")
        fi
        return 0
    fi
    was_installed redis || return 0

    # The one the system starts for everybody, which merkeb turned off:
    # turned on again, or with something kept in it, it is somebody's.
    for service in redis-server redis valkey-server valkey; do
        # Only "enabled": a name that is another's alias, or a unit that
        # cannot be turned on at all, is not somebody's choice.
        if [ "$(systemctl is-enabled "$service" 2>/dev/null || true)" = "enabled" ] \
            || systemctl is-active --quiet "$service" 2>/dev/null; then
            used="its service $service is in use"
        fi
    done
    for file in /var/lib/redis /var/lib/valkey; do
        if [ -d "$file" ] && [ -n "$(ls -A "$file" 2>/dev/null)" ]; then
            used="$file holds data"
        fi
    done
    if [ -n "$used" ]; then
        LEFT+=("Redis, which merkeb installed but something else uses now ($used)")
        return 0
    fi
    package="$(sed -n 's/^redis-package //p' /etc/merkeb/installed 2>/dev/null | head -n 1)"
    [ -n "$package" ] || return 0
    say "Removing Redis, which merkeb installed and nothing else uses"
    if command -v apt-get >/dev/null; then
        DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 purge -y \
            "$package" "${package%-server}-tools" >/dev/null 2>&1 \
            || LEFT+=("the Redis packages, which could not be removed: apt-get purge $package")
        DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 autoremove -y >/dev/null 2>&1 || true
    elif command -v dnf >/dev/null; then
        dnf remove -y "$package" >/dev/null 2>&1 \
            || LEFT+=("the Redis package, which could not be removed: dnf remove $package")
    elif command -v pacman >/dev/null; then
        pacman -Rns --noconfirm "$package" >/dev/null 2>&1 \
            || LEFT+=("the Redis package, which could not be removed: pacman -Rns $package")
    fi
    # Empty, or they would have counted as in use.
    rm -rf /var/lib/redis /var/lib/valkey /var/log/redis /var/log/valkey
    rm -rf /etc/redis /etc/valkey 2>/dev/null || true
}

# MongoDB is merkeb's own on this machine: its programs, its service and
# its user. Its files go with the rest of the data.
remove_mongodb() {
    [ -e /etc/systemd/system/merkeb-mongodb.service ] || getent passwd merkeb-mongodb >/dev/null 2>&1 || return 0
    systemctl disable --now merkeb-mongodb >/dev/null 2>&1 || true
    rm -f /etc/systemd/system/merkeb-mongodb.service
    systemctl daemon-reload >/dev/null 2>&1 || true
    systemctl reset-failed merkeb-mongodb >/dev/null 2>&1 || true
    pkill -KILL -u merkeb-mongodb 2>/dev/null || true
    userdel merkeb-mongodb 2>/dev/null || true
    groupdel merkeb-mongodb 2>/dev/null || true
    if [ "$KEEP_DATA" = "yes" ]; then
        LEFT+=("the MongoDB databases of the apps, stopped: setting merkeb up again starts them (kept: --keep-data)")
    else
        say "Removed MongoDB and its databases"
    fi
}

# The images, containers and kept directories of the apps that are run
# from a Dockerfile are in a store of merkeb's own. Podman goes when
# merkeb brought it and nothing of anybody else's is in it.
remove_containers() {
    local store="$DATA/containers" run=/run/merkeb/containers driver mount
    if [ -e "$ETC/containers" ] || [ -d "$store" ]; then
        if [ "$KEEP_DATA" = "yes" ]; then
            LEFT+=("the images and kept directories of the apps run from a Dockerfile, in $store (kept: --keep-data)")
            return 0
        fi
        driver="$(sed -n 's/^driver=//p' "$ETC/containers" 2>/dev/null | head -n 1)"
        if command -v podman >/dev/null 2>&1 && [ -n "$driver" ]; then
            HOME=/root podman --root "$store/storage" --runroot "$run" --tmpdir "$run/libpod" \
                --storage-driver "$driver" system reset --force >/dev/null 2>&1 || true
        fi
        # What is still mounted below it, deepest first.
        while IFS= read -r mount; do
            [ -n "$mount" ] || continue
            umount -l "$mount" >/dev/null 2>&1 || true
        done < <(awk -v a="$store" -v b="/run/merkeb" 'index($2, a) == 1 || index($2, b) == 1 {print $2}' /proc/mounts | sort -r)
        rm -rf "$store" /run/merkeb
        if command -v semanage >/dev/null 2>&1; then
            semanage fcontext -d -e /var/lib/containers "$store" >/dev/null 2>&1 || true
        fi
        say "Removed the images and containers of the apps"
    fi
    if was_installed catatonit; then
        if command -v apt-get >/dev/null; then
            DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 purge -y catatonit >/dev/null 2>&1 || true
        elif command -v dnf >/dev/null; then
            dnf remove -y catatonit >/dev/null 2>&1 || true
        elif command -v pacman >/dev/null; then
            pacman -Rns --noconfirm catatonit >/dev/null 2>&1 || true
        fi
    fi
    was_installed podman || return 0
    command -v podman >/dev/null 2>&1 || return 0
    if [ -n "$(HOME=/root podman ps --all --quiet 2>/dev/null)" ] \
        || [ -n "$(HOME=/root podman images --quiet 2>/dev/null)" ]; then
        LEFT+=("Podman, which merkeb installed but which holds containers or images of somebody else now")
        return 0
    fi
    say "Removing Podman, which merkeb installed and nothing else uses"
    if command -v apt-get >/dev/null; then
        DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 purge -y podman >/dev/null 2>&1 \
            || LEFT+=("the Podman package, which could not be removed: apt-get purge podman")
        DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 autoremove -y >/dev/null 2>&1 || true
    elif command -v dnf >/dev/null; then
        dnf remove -y podman >/dev/null 2>&1 \
            || LEFT+=("the Podman package, which could not be removed: dnf remove podman")
    elif command -v pacman >/dev/null; then
        pacman -Rns --noconfirm podman >/dev/null 2>&1 \
            || LEFT+=("the Podman package, which could not be removed: pacman -Rns podman")
    fi
    # Nothing was in them, or Podman would have stayed.
    rm -rf /var/lib/containers /run/containers /run/libpod
}

# Take merkeb's lines out of the Caddyfile, and Caddy itself when merkeb
# brought it.
remove_proxy() {
    rm -f /etc/systemd/system/caddy.service.d/merkeb.conf
    rmdir /etc/systemd/system/caddy.service.d 2>/dev/null || true
    if [ -f "$CADDY_FILE" ]; then
        local new
        new="$(mktemp)"
        # The import, its comment, and the command socket. A block of
        # global options that held nothing but that socket goes whole.
        awk -v import_line="import $CADDY_DIR/*.caddy" -v admin="admin $CADDY_ADMIN" '
            { lines[NR] = $0 }
            END {
                for (i = 1; i <= NR; i++) {
                    line = lines[i]; bare = line; gsub(/^[ \t]+|[ \t]+$/, "", bare)
                    if (bare == import_line) continue
                    if (bare == "# Sites of apps deployed with merkeb.") continue
                    if (bare == "# Added by merkeb: Caddy takes commands on a socket only root can open.") continue
                    if (bare == admin) continue
                    if (bare == "{") {
                        next_bare = lines[i + 1]; gsub(/^[ \t]+|[ \t]+$/, "", next_bare)
                        after = lines[i + 2]; gsub(/^[ \t]+|[ \t]+$/, "", after)
                        if (next_bare == admin && after == "}") { i += 2; continue }
                    }
                    # The empty line that followed what was taken out
                    # of the top of the file.
                    if (!printed && bare == "") continue
                    printed = 1
                    print line
                }
            }' "$CADDY_FILE" > "$new"
        cat "$new" > "$CADDY_FILE"
        rm -f "$new"
    fi
    rm -rf "$CADDY_DIR"
    systemctl daemon-reload
    command -v caddy >/dev/null || return 0

    if was_installed caddy; then
        say "Removing Caddy, which merkeb installed"
        systemctl disable --now caddy >/dev/null 2>&1 || true
        if command -v apt-get >/dev/null; then
            DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 purge -y caddy >/dev/null 2>&1 \
                || LEFT+=("the Caddy package, which could not be removed: apt-get purge caddy")
        elif command -v dnf >/dev/null; then
            dnf remove -y caddy >/dev/null 2>&1 \
                || LEFT+=("the Caddy package, which could not be removed: dnf remove caddy")
            if was_installed copr-caddy; then
                dnf copr remove -y @caddy/caddy >/dev/null 2>&1 || true
            fi
        elif command -v pacman >/dev/null; then
            pacman -Rns --noconfirm caddy >/dev/null 2>&1 \
                || LEFT+=("the Caddy package, which could not be removed: pacman -Rns caddy")
        fi
        if was_installed caddy-repository; then
            rm -f /etc/apt/sources.list.d/merkeb-caddy.list /usr/share/keyrings/merkeb-caddy.asc
        fi
        rm -rf /etc/caddy /var/lib/caddy
    else
        # Somebody's own Caddy: it goes on serving what it served before.
        if caddy validate --config "$CADDY_FILE" --adapter caddyfile >/dev/null 2>&1; then
            systemctl restart caddy >/dev/null 2>&1 || true
        fi
        LEFT+=("Caddy, which is not known to have come with merkeb. Its $CADDY_FILE no longer loads merkeb's sites")
    fi
}

# Close what `open_ports` opened.
close_ports() {
    local entry tool port changed=no
    [ -f "$INSTALLED" ] || return 0
    while IFS= read -r entry; do
        case "$entry" in port:*) ;; *) continue ;; esac
        tool="$(echo "$entry" | cut -d: -f2)"
        port="$(echo "$entry" | cut -d: -f3)"
        # The port of the control server stays open if another one of
        # merkeb's programs is not what uses it: only ours were noted.
        case "$tool" in
            ufw) ufw delete allow "$port/tcp" >/dev/null 2>&1 || true ;;
            firewalld)
                firewall-cmd --quiet --permanent --remove-port="$port/tcp" 2>/dev/null || true
                firewall-cmd --quiet --remove-port="$port/tcp" 2>/dev/null || true
                ;;
            iptables)
                iptables -D INPUT -p tcp --dport "$port" -j ACCEPT 2>/dev/null || true
                changed=yes
                ;;
        esac
        say "Closed port $port in the server's firewall ($tool)"
    done < "$INSTALLED"
    if [ "$changed" = "yes" ]; then
        if command -v netfilter-persistent >/dev/null; then
            netfilter-persistent save >/dev/null 2>&1 || true
        elif [ -f /etc/iptables/rules.v4 ]; then
            iptables-save > /etc/iptables/rules.v4
        elif [ -f /etc/sysconfig/iptables ]; then
            iptables-save > /etc/sysconfig/iptables
        fi
    fi
}

uninstall() {
    LEFT=()
    [ -f /etc/systemd/system/merkebd.service ] || [ -f /etc/systemd/system/merkeb-agent.service ] \
        || [ -d "$DATA" ] || [ -d "$ETC" ] || fail "merkeb is not installed on this server"

    say "Stopping merkeb and the apps it runs"
    systemctl disable --now merkeb-agent merkebd >/dev/null 2>&1 || true
    local unit user
    while IFS= read -r unit; do
        [ -n "$unit" ] || continue
        systemctl stop "$unit" >/dev/null 2>&1 || true
        systemctl reset-failed "$unit" >/dev/null 2>&1 || true
    done < <(systemctl list-units --all --plain --no-legend 'merkeb-app-*' 'merkeb-build-*' 2>/dev/null | awk '{print $1}')
    systemctl stop merkeb-apps.slice merkeb-builds.slice merkeb.slice >/dev/null 2>&1 || true

    if [ "$KEEP_DATA" = "yes" ]; then
        LEFT+=("$DATA and $ETC, with every release, backup, setting and key (kept: --keep-data)")
        LEFT+=("the PostgreSQL and MySQL databases of the apps (kept: --keep-data)")
    else
        remove_databases
        remove_mysql_databases
    fi
    remove_redis
    remove_mongodb
    remove_containers
    remove_proxy
    close_ports

    if was_installed swap && [ -e /swapfile ]; then
        swapoff /swapfile 2>/dev/null || true
        rm -f /swapfile
        sed -i '\|^/swapfile none swap sw 0 0$|d' /etc/fstab
        say "Removed the swap space merkeb added"
    elif [ -e /swapfile ]; then
        LEFT+=("/swapfile, which is not known to be merkeb's (to remove it: swapoff /swapfile, delete it and its line in /etc/fstab)")
    fi
    if was_installed build-tools; then
        LEFT+=("the compiler, make and git that merkeb installed, since other programs may use them by now")
    fi

    # The users apps ran as, and the one merkebd ran as.
    while IFS= read -r user; do
        [ -n "$user" ] || continue
        pkill -KILL -u "$user" 2>/dev/null || true
        userdel "$user" 2>/dev/null || true
    done < <(getent passwd | awk -F: '$1 ~ /^mkb-[0-9a-f]+$/ {print $1}')
    if [ "$KEEP_DATA" != "yes" ]; then
        pkill -KILL -u "$RUN_USER" 2>/dev/null || true
        userdel "$RUN_USER" 2>/dev/null || true
        groupdel "$RUN_USER" 2>/dev/null || true
    fi

    rm -f /etc/systemd/system/merkebd.service /etc/systemd/system/merkeb-agent.service \
        /etc/sudoers.d/merkeb-databases
    rm -f "$PREFIX/merkebd" "$PREFIX/merkeb-agent" "$PREFIX"/.merkebd.* "$PREFIX"/.merkeb-agent.*
    rm -rf "$LIB"
    if [ "$KEEP_DATA" != "yes" ]; then
        rm -rf "$DATA" "$ETC"
    fi
    systemctl daemon-reload

    say "merkeb is removed from this server"
    if [ "${#LEFT[@]}" -gt 0 ]; then
        echo "Left in place:"
        local item
        for item in "${LEFT[@]}"; do
            echo "  - $item"
        done
    fi
}

case "$ROLE" in
    control) install_control ;;
    agent) install_agent ;;
    upgrade) upgrade ;;
    uninstall) uninstall ;;
    *) fail "ROLE must be control, agent, upgrade or uninstall" ;;
esac

echo "-----MERKEB-DONE-----"
