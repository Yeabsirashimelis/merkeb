#!/usr/bin/env bash
# Uses merkeb the way a person does, against a real Linux machine over SSH:
# sets it up, deploys a project of several services with a database, backs
# up, rolls back, deploys the way a push to GitHub does, reads the audit
# trail, and uninstalls again.
#
# It installs and removes software on the machine it is pointed at. Run it
# against a CI runner or a virtual machine made for the purpose, never
# against a server that is in use.
#
#   MERKEB_SYSTEM_TEST=yes TARGET=root@203.0.113.10 BIN=target/release \
#       scripts/system-test.sh
#
#   TARGET     user@host to set up (root, or a user with passwordless sudo)
#   SSH_PORT   its SSH port, when not 22
#   IDENTITY   SSH private key file
#   BIN        directory with merkebd and merkeb-agent built for that machine;
#              without it the published release is downloaded
#   ADDRESS    address this computer reaches the machine's API at
#              (default: the host in TARGET)
#   MERKEB     the merkeb program to test (default: merkeb)
#   DASHBOARD_TEST  `yes` to click through the dashboard in a browser as
#              well; needs Node.js with the `playwright` package and its
#              Chromium
#
# shellcheck disable=SC2016  # what runs on the machine is quoted to expand there
set -euo pipefail

[ "${MERKEB_SYSTEM_TEST:-}" = "yes" ] || {
    echo "This installs and removes software on TARGET. Set MERKEB_SYSTEM_TEST=yes to run it against a machine made for it." >&2
    exit 2
}
: "${TARGET:?TARGET is not set (user@host)}"
MERKEB="${MERKEB:-merkeb}"
HERE="$(cd "$(dirname "$0")" && pwd)"
HOST="${TARGET#*@}"
ADDRESS="${ADDRESS:-$HOST}"

WORK="$(mktemp -d)"
export MERKEB_HOME="$WORK/home"
MERKEB_PASSWORD="st-$(od -An -N9 -tx1 /dev/urandom | tr -d ' \n')"
export MERKEB_PASSWORD

ssh_options=(-o BatchMode=yes -o ConnectTimeout=30 -o ConnectionAttempts=3)
connection=()
[ -z "${SSH_PORT:-}" ] || { ssh_options+=(-p "$SSH_PORT"); connection+=(--ssh-port "$SSH_PORT"); }
[ -z "${IDENTITY:-}" ] || { ssh_options+=(-i "$IDENTITY"); connection+=(--identity "$IDENTITY"); }
from=()
# merkeb is run from other directories than this one.
[ -z "${BIN:-}" ] || from=(--from "$(cd "$BIN" && pwd)")

step() { printf '\n── %s\n' "$*"; }
die() { printf '\nFAILED: %s\n' "$*" >&2; exit 1; }

# Run a command on the machine as root.
remote() {
    local sudo="sudo -n "
    [ "${TARGET%%@*}" != "root" ] || sudo=""
    # shellcheck disable=SC2029  # expanded here on purpose
    ssh "${ssh_options[@]}" "$TARGET" "${sudo}bash -c $(printf '%q' "$1")"
}

# Run merkeb, show what it says, and keep it in $said.
said=""
where="$WORK"
m() {
    local status=0
    said="$(cd "$where" && "$MERKEB" "$@" 2>&1 </dev/null)" || status=$?
    printf '%s\n' "$said" | sed 's/^/    /'
    return "$status"
}
# Run the rest in a directory: inside ./api m deploy
inside() {
    local status=0
    where="$1"
    shift
    "$@" || status=$?
    where="$WORK"
    return "$status"
}
# The same, for a command that has to be refused.
refused() {
    if m "$@"; then
        die "\`merkeb $*\` went through, and it must not"
    fi
}
expect() {
    case "$said" in
        *"$1"*) ;;
        *) die "expected to read: $1" ;;
    esac
}
# What an app answers on its port, asked on the machine itself.
answer() { remote "curl -s --max-time 10 http://127.0.0.1:$1$2" || true; }
status_of() { remote "curl -s -o /dev/null --max-time 10 -w '%{http_code}' http://127.0.0.1:$1$2" || true; }

# ── A project of three services ────────────────────────────────────────────
PROJECT="$WORK/stshop"
mkdir -p "$PROJECT/api" "$PROJECT/web/uploads" "$PROJECT/broken"
cat > "$PROJECT/merkeb.toml" <<'EOF'
name = "stshop"
services = ["api", "web", "broken"]
EOF

cat > "$PROJECT/api/server.py" <<'EOF'
import http.server, os, subprocess

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        asked = subprocess.run(
            ["psql", os.environ["DATABASE_URL"], "-tAc", "select count(*) from notes"],
            capture_output=True, text=True)
        body = "version=1 notes=%s greeting=%s" % (asked.stdout.strip(), os.environ.get("GREETING", ""))
        self.send_response(200 if asked.returncode == 0 else 500)
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *args):
        pass

http.server.HTTPServer(("0.0.0.0", int(os.environ["PORT"])), Handler).serve_forever()
EOF
cat > "$PROJECT/api/merkeb.toml" <<'EOF'
name = "stshop-api"
runtime = "system"
command = "python3 server.py"
release = "psql \"$DATABASE_URL\" -c 'CREATE TABLE IF NOT EXISTS notes(id serial primary key, body text)' -c \"INSERT INTO notes(body) VALUES ('deployed')\""
database = "postgres"
port = 18081
EOF
# Settings of the computer it was written on: these must stay here.
printf 'GREETING=hello\nNODE_ENV=development\n' > "$PROJECT/api/.env"
printf 'TOKEN=not-for-the-server\n' > "$PROJECT/api/.env.staging"

cat > "$PROJECT/web/merkeb.toml" <<'EOF'
name = "stshop-web"
static = "."
port = 18082
EOF
echo '<h1>stshop</h1>' > "$PROJECT/web/index.html"
echo 'CREATE TABLE secret();' > "$PROJECT/web/dump.sql"
printf '#!/bin/sh\r\necho started\r\n' > "$PROJECT/web/hello.sh"

cat > "$PROJECT/broken/merkeb.toml" <<'EOF'
name = "stshop-broken"
runtime = "system"
build = "echo this build fails; exit 7"
command = "sleep 600"
port = 18083
EOF
echo 'x' > "$PROJECT/broken/file.txt"

# ── Set up ─────────────────────────────────────────────────────────────────
step "Setting the machine up"
m setup "$TARGET" "${connection[@]}" "${from[@]}" --address "$ADDRESS" --username st-admin \
    || die "setup did not finish"
m whoami || die "not logged in after setup"
expect "st-admin"

# ── Deploy ─────────────────────────────────────────────────────────────────
step "A project that is wired by addresses cannot be created without domains"
mkdir -p "$WORK/wired"
cat > "$WORK/wired/merkeb.toml" <<'EOF'
name = "st-wired"
runtime = "system"
command = "sleep 600"

[env]
SELF = "${url}/callback"
EOF
inside "$WORK/wired" refused deploy --no-domain
expect "--no-domain creates it without one"
m apps || die "could not list apps"
case "$said" in *st-wired*) die "the app was created although its deploy was refused" ;; esac

step "Deploying the project: two services come up, one fails, and it is said which"
inside "$PROJECT" refused deploy --import-env
expect "1 of 3 services did not deploy"
expect "broken"
expect "stshop is live, in part"
# What packing did is said.
expect ".env.staging"
expect "Windows line endings"
# The copy of the database from before the migration.
expect "Copying the database before the release command changes it"

[ "$(answer 18081 /)" = "version=1 notes=1 greeting=hello" ] \
    || die "the API answers: $(answer 18081 /)"
[ "$(status_of 18082 /)" = "200" ] || die "the site does not answer"
[ "$(status_of 18082 /dump.sql)" = "404" ] || die "the site hands out a database dump"
[ "$(status_of 18082 /merkeb.toml)" = "404" ] || die "the site hands out merkeb.toml"
remote 'd="$(ls -dt /var/lib/merkeb/agent/apps/*/releases/* | head -n 40 | while read -r r; do [ -f "$r/hello.sh" ] && echo "$r" && break; done)"; [ -d "$d/uploads" ] && ! grep -q "$(printf "\r")" "$d/hello.sh"' \
    || die "the empty folder is missing on the server, or the script kept its Windows line endings"

step "Nothing changed: nothing is deployed again"
inside "$PROJECT/web" m deploy || die "deploying the unchanged site failed"
expect "has not changed"

# ── The database ───────────────────────────────────────────────────────────
step "Backups"
inside "$PROJECT/api" m db backups || die "could not list backups"
expect "before-release"
expect "before v1 of stshop-api"
inside "$PROJECT/api" m db backup || die "the backup failed"

step "A second release, and back to the first"
sed -i.bak 's/version=1/version=2/' "$PROJECT/api/server.py" && rm -f "$PROJECT/api/server.py.bak"
inside "$PROJECT/api" m deploy || die "the second deploy failed"
[ "$(answer 18081 /)" = "version=2 notes=2 greeting=hello" ] \
    || die "after the second deploy the API answers: $(answer 18081 /)"
inside "$PROJECT/api" m rollback || die "the rollback failed"
expect "going back does not undo their migrations"
# The first release runs again, and its release command did not: still two rows.
[ "$(answer 18081 /)" = "version=1 notes=2 greeting=hello" ] \
    || die "after the rollback the API answers: $(answer 18081 /)"

# ── Deploying on a push ────────────────────────────────────────────────────
step "A push deploys: a runner with only the workflow and its token"
git -C "$PROJECT" init -q
git -C "$PROJECT" remote add origin https://github.com/st-nobody/stshop.git
inside "$PROJECT/api" m github || die "\`merkeb github\` failed"
expect "Wrote .github/workflows/merkeb.yml"
# Nothing here is logged in to GitHub, so the token is shown.
token="$(printf '%s\n' "$said" | grep -o 'merkeb_token_[A-Za-z0-9_-]*' | head -n 1)"
[ -n "$token" ] || die "the access token was not shown"
workflow="$PROJECT/.github/workflows/merkeb.yml"
grep -q 'working-directory: "api"' "$workflow" || die "the workflow does not deploy from api"
# What a runner has: the files, what the workflow says, the secret, no login.
runner="$WORK/runner"
mkdir -p "$runner/home"
cp -R "$PROJECT" "$runner/checkout"
sed -n '/SERVER_CERTIFICATE: |/,/END CERTIFICATE/p' "$workflow" | sed '1d; s/^ *//' > "$runner/server.pem"
[ -s "$runner/server.pem" ] || die "the workflow does not hold the server's certificate"
server="$(sed -n 's/^ *MERKEB_SERVER: "\(.*\)"$/\1/p' "$workflow")"
[ -n "$server" ] || die "the workflow does not name the server"
sed -i.bak 's/version=2/version=3/' "$runner/checkout/api/server.py" && rm -f "$runner/checkout/api/server.py.bak"
pushed() {
    local status=0
    said="$(cd "$runner/checkout/api" && MERKEB_HOME="$runner/home" MERKEB_SERVER="$server" \
        MERKEB_TOKEN="$token" MERKEB_CA_CERT="$runner/server.pem" "$MERKEB" deploy 2>&1 </dev/null)" || status=$?
    printf '%s\n' "$said" | sed 's/^/    /'
    return "$status"
}
pushed || die "the deploy of the runner failed"
[ "$(answer 18081 /)" = "version=3 notes=3 greeting=hello" ] \
    || die "after the push the API answers: $(answer 18081 /)"
inside "$PROJECT/api" m github --remove || die "\`merkeb github --remove\` failed"
expect "Removed the access token"
[ ! -e "$workflow" ] || die "the workflow is still there"
if pushed; then die "the token still deploys after it was removed"; fi

# ── What the apps use ──────────────────────────────────────────────────────
step "What an app uses is read from the machine"
# Memory with the first reading, the processor with the second: it is the
# share of the time between two.
measured=""
for _ in $(seq 1 40); do
    inside "$PROJECT/api" m metrics >/dev/null || die "\`merkeb metrics\` failed"
    case "$said" in *"CPU     latest"*) measured=yes; break ;; esac
    sleep 5
done
printf '%s\n' "$said" | sed 's/^/    /'
[ -n "$measured" ] || die "no reading of the processor arrived"
printf '%s\n' "$said" | grep -Eq 'Memory  latest [1-9][0-9.]* (MB|GB)' \
    || die "the memory of a running Python server is not a few megabytes"
printf '%s\n' "$said" | grep -Eq 'CPU     latest [0-9]+\.[0-9]%' \
    || die "the processor use is not a share"
# What is counted is what the kernel counts for the app's own unit.
counted="$(remote 'cat /sys/fs/cgroup/merkeb.slice/merkeb-apps.slice/merkeb-app-*/memory.current | wc -l')"
[ "${counted:-0}" -ge 1 ] || die "the kernel keeps no count for the app units"
# A site is served by the proxy: it has no process of its own to measure.
inside "$PROJECT/web" m metrics || die "\`merkeb metrics\` failed for the site"
expect "No readings of stshop-web"
inside "$PROJECT/api" refused metrics --hours 500
expect "kept for a week"

# ── The dashboard ──────────────────────────────────────────────────────────
# Where a browser and scripts/dashboard-test.mjs can be run (DASHBOARD_TEST).
if [ "${DASHBOARD_TEST:-}" = "yes" ]; then
    step "The dashboard: an app to use up, with two releases and a database"
    DASH="$WORK/stdash"
    mkdir -p "$DASH"
    cat > "$DASH/server.py" <<'EOF'
import http.server, os

# The dashboard has to show this as the text it is.
print('<img src=x onerror="window.hacked=1">', flush=True)
print("secret is set" if os.environ.get("DASH_SECRET") else "secret is not set", flush=True)

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"dash 1")

    def log_message(self, *args):
        pass

http.server.HTTPServer(("0.0.0.0", int(os.environ["PORT"])), Handler).serve_forever()
EOF
    cat > "$DASH/merkeb.toml" <<'EOF'
name = "st-dash"
runtime = "system"
command = "python3 server.py"
database = "postgres"
EOF
    inside "$DASH" m deploy || die "deploying the dashboard's app failed"
    sed -i.bak 's/dash 1/dash 2/' "$DASH/server.py" && rm -f "$DASH/server.py.bak"
    inside "$DASH" m deploy || die "the second deploy of the dashboard's app failed"

    # Start the dashboard of the login in $1 on port $2: its address is then
    # in $dashboard_url and its process in $dashboard_pid.
    dashboard_url=""
    dashboard_pid=""
    open_dashboard() {
        MERKEB_HOME="$1" "$MERKEB" dashboard --no-open --port "$2" > "$WORK/dashboard-$2.out" 2>&1 &
        dashboard_pid=$!
        for _ in $(seq 1 30); do
            dashboard_url="$(grep -o "http://127.0.0.1:$2/#key=[0-9a-f]*" "$WORK/dashboard-$2.out" | head -n 1 || true)"
            [ -z "$dashboard_url" ] || return 0
            sleep 1
        done
        sed 's/^/    /' "$WORK/dashboard-$2.out"
        die "the dashboard did not start"
    }
    close_dashboard() {
        kill "$dashboard_pid" 2>/dev/null || true
        wait "$dashboard_pid" 2>/dev/null || true
        if curl -s -o /dev/null --max-time 5 "http://127.0.0.1:$1/"; then
            die "the dashboard still answers after it was stopped"
        fi
    }

    step "The dashboard, clicked through in a browser"
    open_dashboard "$MERKEB_HOME" 4790
    if ! DASHBOARD_URL="$dashboard_url" APP=st-dash DATABASE=st_dash node "$HERE/dashboard-test.mjs"; then
        close_dashboard 4790
        die "the dashboard does not work"
    fi
    close_dashboard 4790
    m apps || die "could not list apps"
    case "$said" in *st-dash*) die "the app deleted in the dashboard is still there" ;; esac

    step "The dashboard of somebody who is not an administrator"
    MERKEB_NEW_PASSWORD="$MERKEB_PASSWORD" m user add -u st-user || die "could not add a user"
    MERKEB_HOME="$WORK/user-home" m login -u st-user --server "$server" --ca-cert "$runner/server.pem" \
        || die "the user could not log in"
    open_dashboard "$WORK/user-home" 4791
    if ! DASHBOARD_URL="$dashboard_url" ROLE=user node "$HERE/dashboard-test.mjs"; then
        close_dashboard 4791
        die "the dashboard of a user does not work"
    fi
    close_dashboard 4791
fi

# ── After a restart, without the control server ────────────────────────────
step "The apps come back after a restart while the control server is down"
remote "systemctl stop merkebd merkeb-agent; systemctl stop 'merkeb-app-*' 2>/dev/null; systemctl start merkeb-agent"
came_back=no
for _ in $(seq 1 30); do
    if [ "$(status_of 18081 /)" = "200" ] && [ "$(status_of 18082 /)" = "200" ]; then
        came_back=yes
        break
    fi
    sleep 1
done
remote "systemctl start merkebd"
[ "$came_back" = "yes" ] || die "the apps did not start without the control server"
for _ in $(seq 1 30); do
    if m whoami >/dev/null 2>&1; then break; fi
    sleep 1
done

# ── Who did what ───────────────────────────────────────────────────────────
step "The audit trail"
m audit -n 100 || die "could not read the audit trail"
expect "created the app 'stshop-api'"
expect "deployed the app 'stshop-api'"
expect "rolled the app 'stshop-api' back"
expect "created the database 'stshop_api'"

# ── A copy of everything ───────────────────────────────────────────────────
step "A snapshot of the server's own data"
m server backup "$WORK/snapshot.mkb" || die "the snapshot failed"
[ -s "$WORK/snapshot.mkb" ] || die "the snapshot is empty"

# ── Uninstall ──────────────────────────────────────────────────────────────
step "Taking merkeb off the machine again"
m server uninstall "$TARGET" "${connection[@]}" --yes || die "uninstall did not finish"
remote '
    left=""
    for path in /var/lib/merkeb /etc/merkeb /usr/local/lib/merkeb /usr/local/bin/merkebd \
        /usr/local/bin/merkeb-agent /etc/systemd/system/merkebd.service \
        /etc/systemd/system/merkeb-agent.service /etc/systemd/system/caddy.service.d/merkeb.conf; do
        [ ! -e "$path" ] || left="$left $path"
    done
    [ -z "$(getent passwd | grep -E "^(mkb-|merkeb:)")" ] || left="$left users"
    [ -z "$(systemctl list-units --all --plain --no-legend "merkeb*" | grep -v "not-found")" ] || left="$left units"
    ! grep -qs merkeb /etc/caddy/Caddyfile || left="$left Caddyfile"
    if command -v psql >/dev/null 2>&1; then
        stamped="$(runuser -u postgres -- sh -c "psql -X -q -tA -c \"SELECT count(*) FROM pg_shdescription WHERE description LIKE '"'"'merkeb:%'"'"'\"" 2>/dev/null || echo 0)"
        [ "$stamped" = "0" ] || left="$left databases"
    fi
    [ -z "$left" ] || { echo "still there:$left"; exit 1; }
' || die "uninstall left things behind"
[ "$(status_of 18081 /)" != "200" ] || die "an app still answers after uninstall"

rm -rf "$WORK"
printf '\nPASSED: set up, deployed, backed up, rolled back, deployed on a push, restarted, audited, uninstalled.\n'
