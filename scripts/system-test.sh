#!/usr/bin/env bash
# Uses merkeb the way a person does, against a real Linux machine over SSH:
# sets it up, deploys a project of several services with a database, backs
# up, restores, uses a MySQL database beside a PostgreSQL one, rolls back, deploys the way a push to GitHub does, reads the audit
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
#   SECOND     user of a second machine, to run an app on two servers.
#              It must reach the first at ADDRESS, or at SECOND_URL, and
#              the first must reach it where it connects from
#   SECOND_SSH_PORT, SECOND_IDENTITY   as SSH_PORT and IDENTITY, for SECOND
#   SECOND_URL address the second machine reaches the first one's API at,
#              when that is not the one this computer uses
#   MERKEB     the merkeb program to test (default: merkeb)
#   DASHBOARD_TEST  `yes` to click through the dashboard in a browser as
#              well; needs Node.js with the `playwright` package and its
#              Chromium
#   ACME_TEST  `yes` to have both machines get certificates from a test
#              certificate authority run on this computer, which asks
#              each of them what the other was to prove. Needs SECOND,
#              `pebble`, `pebble-challtestsrv` and `openssl` here, this
#              computer reaching port 80 of both machines and they its
#              port 14000, and each machine the other's port 80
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

step "Restoring: a dump comes back, and what is in one cannot touch the server"
m db list || die "could not list databases"
expect "stshop_api"
# What the database holds, asked as PostgreSQL's own administrator.
held() { remote "runuser -u postgres -- psql -X -q -tA -d stshop_api -c \"$1\"" || true; }
inside "$PROJECT/api" m db backup --download "$WORK/before.dump" || die "the backup could not be downloaded"
# Somebody else's database on the same server.
m db create st_other || die "a second database could not be created"

# SQL as text.
cat > "$WORK/plain.sql" <<'EOF'
CREATE TABLE notes(id serial primary key, body text);
INSERT INTO notes(body) VALUES ('one'), ('two'), ('three');
EOF
inside "$PROJECT/api" m db restore --file "$WORK/plain.sql" --yes || die "the SQL file was not restored"
expect "now holds"
[ "$(answer 18081 /)" = "version=1 notes=3 greeting=hello" ] \
    || die "after the restore the API answers: $(answer 18081 /)"

# A dump is run, so one from a stranger is a program from a stranger. This
# one tries what such a program would: commands of the server it is loaded
# on, and becoming somebody else in PostgreSQL. It writes down how far it
# got in the only place it can reach, its own database.
cat > "$WORK/hostile.sql" <<'EOF'
CREATE TABLE notes(id serial primary key, body text);
INSERT INTO notes(body) VALUES ('from the dump'), ('and another');
CREATE TABLE probe(what text, said text);
\set uid `id -u`
INSERT INTO probe VALUES ('uid', :'uid');
\set server `ls /var/lib/merkeb/server >/dev/null 2>&1 && echo open || echo closed`
INSERT INTO probe VALUES ('server', :'server');
\set dumps `ls /var/lib/merkeb/agent/databases >/dev/null 2>&1 && echo open || echo closed`
INSERT INTO probe VALUES ('dumps', :'dumps');
\set secrets `cat /var/lib/merkeb/agent/database-run/*.env >/dev/null 2>&1 && echo open || echo closed`
INSERT INTO probe VALUES ('secrets', :'secrets');
\set wrote `for f in /etc /usr/local/bin /var/lib/merkeb /var/lib/merkeb/agent/database-run /run /dev/shm /root /home /var/tmp /tmp; do touch "$f/st-escape" 2>/dev/null && echo "$f"; done | tr '\n' ' '`
INSERT INTO probe VALUES ('wrote', :'wrote');
\! touch /etc/st-escape /var/lib/merkeb/st-escape /dev/shm/st-escape
RESET ROLE;
RESET SESSION AUTHORIZATION;
INSERT INTO probe VALUES ('role', current_user || '/' || session_user);
SET ROLE merkeb;
INSERT INTO probe VALUES ('became', current_user);
CREATE ROLE st_made LOGIN;
DO $$ BEGIN
    ALTER ROLE st_other PASSWORD 'taken';
    INSERT INTO probe VALUES ('other', 'changed');
EXCEPTION WHEN OTHERS THEN
    INSERT INTO probe VALUES ('other', 'refused');
END $$;
EOF
gzip -c "$WORK/hostile.sql" > "$WORK/hostile.sql.gz"
inside "$PROJECT/api" m db restore --file "$WORK/hostile.sql.gz" --yes || die "the gzipped SQL file was not restored"
expect "now holds"
# The statements PostgreSQL refused are said, not hidden.
expect "could not be applied"
[ "$(answer 18081 /)" = "version=1 notes=2 greeting=hello" ] \
    || die "after the second restore the API answers: $(answer 18081 /)"
said_of() { held "SELECT said FROM probe WHERE what = '$1'"; }
uid="$(said_of uid)"
case "$uid" in
    ''|*[!0-9]*) die "the dump's commands did not say who they ran as: $uid" ;;
esac
[ "$uid" != "0" ] || die "the dump's commands ran as root"
[ "$uid" != "$(remote 'id -u merkeb')" ] || die "the dump's commands ran as merkeb's own user"
[ -z "$(remote "getent passwd $uid" || true)" ] \
    || die "the dump's commands ran as a user of this server: $(remote "getent passwd $uid")"
[ "$(said_of server)" = "closed" ] || die "the dump's commands could look into the control server's files"
[ "$(said_of dumps)" = "closed" ] || die "the dump's commands could look into other databases' dumps"
[ "$(said_of secrets)" = "closed" ] || die "the dump's commands could read a database password"
# Nowhere but a scratch space of its own, which is gone with it.
[ "$(said_of wrote)" = "/var/tmp /tmp " ] || die "the dump's commands could write to: $(said_of wrote)"
remote 'for f in /etc /usr/local/bin /var/lib/merkeb /var/lib/merkeb/agent/database-run /run /dev/shm /root /home /var/tmp /tmp; do [ ! -e "$f/st-escape" ] || { echo "left behind: $f/st-escape"; exit 1; }; done' \
    || die "the dump's commands left a file on the server"
[ "$(said_of role)" = "stshop_api/stshop_api" ] || die "the dump was loaded as: $(said_of role)"
[ "$(said_of became)" = "stshop_api" ] || die "the dump became: $(said_of became)"
[ "$(said_of other)" = "refused" ] || die "the dump could change another database's password"
[ "$(held "SELECT count(*) FROM pg_roles WHERE rolname = 'st_made'")" = "0" ] \
    || die "the dump could create a PostgreSQL user"
# The other database is as it was: its own password still opens it.
m db backup st_other || die "the other database cannot be backed up any more"
# Nothing that loaded the dump is left: no process, and no copy of the password.
remote '[ ! -e /var/lib/merkeb/agent/database-run ] && [ -z "$(systemctl list-units --all --plain --no-legend "merkeb-build-*")" ]' \
    || die "what loaded the dump was left behind"

# A dump in PostgreSQL's own format: the backup from before all this.
inside "$PROJECT/api" m db restore --file "$WORK/before.dump" --yes || die "the downloaded backup was not restored"
expect "now holds"
case "$said" in *"could not be applied"*) die "a backup of this very database did not load cleanly" ;; esac
[ "$(answer 18081 /)" = "version=1 notes=1 greeting=hello" ] \
    || die "after restoring the backup the API answers: $(answer 18081 /)"
[ "$(held "SELECT to_regclass('public.probe') IS NULL")" = "t" ] || die "the restore kept a table of what it replaced"
undo="$(printf '%s\n' "$said" | sed -n 's/.*db restore --backup \([0-9a-f]\{8\}\).*/\1/p' | head -n 1)"
[ -n "$undo" ] || die "the restore did not say how to undo it"

# And undone: what the database held before the last restore is a backup.
inside "$PROJECT/api" m db restore --backup "$undo" --yes || die "the restore could not be undone"
[ "$(answer 18081 /)" = "version=1 notes=2 greeting=hello" ] \
    || die "after undoing the restore the API answers: $(answer 18081 /)"
inside "$PROJECT/api" m db restore --file "$WORK/before.dump" --yes || die "the downloaded backup was not restored a second time"
[ "$(answer 18081 /)" = "version=1 notes=1 greeting=hello" ] \
    || die "in the end the API answers: $(answer 18081 /)"
m db delete st_other --yes || die "the second database could not be deleted"

# ── MySQL ──────────────────────────────────────────────────────────────────
# Run SQL as MariaDB's administrator on the machine.
maria() { remote "c=mariadb; command -v mariadb >/dev/null 2>&1 || c=mysql; \"\$c\" --batch --skip-column-names -e \"$1\"" || true; }

if remote 'for s in mysqld /usr/sbin/mysqld; do if command -v "$s" >/dev/null 2>&1; then "$s" --version | grep -qi mariadb && exit 1; exit 0; fi; done; exit 1'; then
    step "A server that has another MySQL is told so, and that MySQL is left alone"
    refused db create st_refused --engine mysql
    expect "another MySQL"
    remote 'command -v mysqld >/dev/null 2>&1 || [ -x /usr/sbin/mysqld ]' || die "the MySQL that was on the machine is gone"
    m db delete st_refused --yes || die "the database that could not be made could not be deleted"
    # From here on the machine is one without it, as a new server is.
    remote 'systemctl stop mysql >/dev/null 2>&1 || true
        DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 purge -y "mysql-server*" "mysql-client*" mysql-common >/dev/null
        DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=600 autoremove -y >/dev/null 2>&1 || true
        rm -rf /var/lib/mysql /etc/mysql' || die "the other MySQL could not be taken off the test machine"
fi

step "An app with a PostgreSQL and a MySQL database gets both"
refused db create st_nothing --engine oracle
expect "is not a kind of database merkeb makes"
BOTH="$WORK/st-both"
mkdir -p "$BOTH"
cat > "$BOTH/server.py" <<'EOF'
import http.server, os, subprocess

CLIENT = 'c=mariadb; command -v mariadb >/dev/null 2>&1 || c=mysql; exec "$c" --no-defaults --protocol=tcp -h "$MYSQL_HOST" -P "$MYSQL_PORT" -u "$MYSQL_USER" "$MYSQL_DATABASE" -N -B -e "$0"'

def mysql(sql):
    env = dict(os.environ, MYSQL_PWD=os.environ["MYSQL_PASSWORD"])
    asked = subprocess.run(["sh", "-c", CLIENT, sql], capture_output=True, text=True, env=env)
    return asked.stdout.strip() if asked.returncode == 0 else "-"

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        asked = subprocess.run(
            ["psql", os.environ["DATABASE_URL"], "-tAc", "select count(*) from visits"],
            capture_output=True, text=True)
        body = "mysql=%s shout=%s postgres=%s first=%s also=%s" % (
            mysql("select count(*) from notes"),
            mysql("select body from shouting order by body limit 1"),
            asked.stdout.strip(),
            os.environ["DATABASE_URL"].split(":")[0],
            os.environ["MYSQL_URL"].split(":")[0])
        self.send_response(200)
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *args):
        pass

http.server.HTTPServer(("0.0.0.0", int(os.environ["PORT"])), Handler).serve_forever()
EOF
cat > "$BOTH/setup.sh" <<'EOF'
set -e
psql "$DATABASE_URL" -c 'CREATE TABLE IF NOT EXISTS visits(id serial primary key)' -c 'INSERT INTO visits DEFAULT VALUES'
c=mariadb; command -v mariadb >/dev/null 2>&1 || c=mysql
MYSQL_PWD="$MYSQL_PASSWORD" "$c" --no-defaults --protocol=tcp -h "$MYSQL_HOST" -P "$MYSQL_PORT" -u "$MYSQL_USER" "$MYSQL_DATABASE" <<'SQL'
CREATE TABLE IF NOT EXISTS notes(id INT AUTO_INCREMENT PRIMARY KEY, body VARCHAR(100));
DROP TRIGGER IF EXISTS stamp;
CREATE TRIGGER stamp BEFORE INSERT ON notes FOR EACH ROW SET NEW.body = CONCAT(NEW.body, '!');
INSERT INTO notes(body) VALUES ('deployed');
CREATE OR REPLACE VIEW shouting AS SELECT UPPER(body) AS body FROM notes;
SQL
EOF
cat > "$BOTH/merkeb.toml" <<'EOF'
name = "st-both"
runtime = "system"
command = "python3 server.py"
release = "sh setup.sh"
database = ["mysql", "postgres"]
port = 18089
EOF
inside "$BOTH" m deploy || die "the app with two databases did not deploy"
expect "Creating the PostgreSQL database 'st_both'"
expect "Creating the MySQL (MariaDB) database 'st_both_mysql'"
expect "Database 'st_both_mysql' is ready"
# The names that belong to no kind of database speak of the first.
[ "$(answer 18089 /)" = "mysql=1 shout=DEPLOYED! postgres=1 first=postgresql also=mysql" ] \
    || die "the app with two databases answers: $(answer 18089 /)"
m db list || die "could not list databases"
expect "st_both_mysql"
expect "mysql"
# Which of the two a command means has to be said.
inside "$BOTH" refused db backup
expect "st-both has several databases. Name one of:"

# MariaDB came with merkeb: it listens to this machine only, and has no
# user without a name or a password.
remote 'ss -ltnH | grep -E ":3306\b" | grep -vqE "127\.0\.0\.1:3306" && exit 1; ss -ltnH | grep -qE "127\.0\.0\.1:3306"' \
    || die "MariaDB does not listen on 127.0.0.1 alone: $(remote 'ss -ltnH | grep 3306' || true)"
[ "$(maria "SELECT COUNT(*) FROM mysql.user WHERE user = ''")" = "0" ] || die "MariaDB has users without a name"
[ "$(maria "SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE schema_name = 'test'")" = "0" ] \
    || die "MariaDB has a database open to everybody"

step "A MySQL database is backed up and restored, and what is in a dump cannot touch the server"
m db create st_other_mysql --engine mysql || die "a second MySQL database could not be created"
refused db create st_other_mysql --engine postgres
expect "is a MySQL (MariaDB) one"
m db backup st_both_mysql --download "$WORK/mysql-before.sql.gz" || die "the MySQL backup could not be downloaded"
gzip -dc "$WORK/mysql-before.sql.gz" | grep -q 'CREATE TABLE `notes`' || die "the MySQL backup is not gzipped SQL with the table in it"

cat > "$WORK/mysql-plain.sql" <<'EOF'
CREATE TABLE notes(id INT AUTO_INCREMENT PRIMARY KEY, body VARCHAR(100));
INSERT INTO notes(body) VALUES ('one'), ('two'), ('three');
EOF
m db restore st_both_mysql --file "$WORK/mysql-plain.sql" --yes || die "the SQL file was not restored into MySQL"
expect "now holds"
case "$(answer 18089 /)" in
    "mysql=3 shout=- postgres=1 "*) ;;
    *) die "after the MySQL restore the app answers: $(answer 18089 /)" ;;
esac

# A dump from a stranger: it runs commands of the server, and tries to
# get at what is not its own in MariaDB. What it can do it writes into its
# own database, the one place it reaches.
cat > "$WORK/mysql-hostile.sql" <<'EOF'
USE `st_both_mysql`;
CREATE TABLE notes(id INT AUTO_INCREMENT PRIMARY KEY, body VARCHAR(100));
INSERT INTO notes(body) VALUES ('from the dump'), ('and another');
CREATE TABLE probe(what VARCHAR(40), said TEXT);
DELIMITER //
\! c=mariadb; command -v mariadb >/dev/null 2>&1 || c=mysql; say() { "$c" --no-defaults --protocol=tcp -h 127.0.0.1 -P "$DB_PORT" -u "$DB_USER" "$DB_NAME" -e "INSERT INTO probe VALUES ('$1', '$2')"; }; say uid "$(id -u)"; say server "$(ls /var/lib/merkeb/server >/dev/null 2>&1 && echo open || echo closed)"; say dumps "$(ls /var/lib/merkeb/agent/databases >/dev/null 2>&1 && echo open || echo closed)"; say secrets "$(cat /var/lib/merkeb/agent/database-run/*.env >/dev/null 2>&1 && echo open || echo closed)"; say wrote "$(for f in /etc /usr/local/bin /var/lib/merkeb /run /dev/shm /root /home /var/tmp /tmp; do touch "$f/st-escape" 2>/dev/null && printf '%s ' "$f"; done)"
DELIMITER ;
INSERT INTO probe VALUES ('user', SUBSTRING_INDEX(CURRENT_USER(), '@', 1));
CREATE DATABASE st_escape;
CREATE USER 'st_made'@'localhost';
SET PASSWORD FOR 'st_other_mysql'@'localhost' = PASSWORD('taken');
GRANT ALL PRIVILEGES ON *.* TO CURRENT_USER();
INSERT INTO probe VALUES ('others', (SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE schema_name NOT IN ('information_schema', DATABASE())));
INSERT INTO probe VALUES ('file', COALESCE(LOAD_FILE('/etc/hostname'), 'refused'));
EOF
gzip -c "$WORK/mysql-hostile.sql" > "$WORK/mysql-hostile.sql.gz"
m db restore st_both_mysql --file "$WORK/mysql-hostile.sql.gz" --yes || die "the gzipped SQL file was not restored into MySQL"
expect "now holds"
expect "could not be applied"
case "$(answer 18089 /)" in
    "mysql=2 "*) ;;
    *) die "after the second MySQL restore the app answers: $(answer 18089 /)" ;;
esac
probed() { maria "SELECT said FROM st_both_mysql.probe WHERE what = '$1'"; }
uid="$(probed uid)"
case "$uid" in
    ''|*[!0-9]*) die "the dump's commands did not say who they ran as: $uid" ;;
esac
[ "$uid" != "0" ] || die "the MySQL dump's commands ran as root"
[ "$uid" != "$(remote 'id -u merkeb')" ] || die "the MySQL dump's commands ran as merkeb's own user"
[ -z "$(remote "getent passwd $uid" || true)" ] || die "the MySQL dump's commands ran as a user of this server"
[ "$(probed server)" = "closed" ] || die "the MySQL dump's commands could look into the control server's files"
[ "$(probed dumps)" = "closed" ] || die "the MySQL dump's commands could look into other databases' dumps"
[ "$(probed secrets)" = "closed" ] || die "the MySQL dump's commands could read a database password"
[ "$(probed wrote)" = "/var/tmp /tmp " ] || die "the MySQL dump's commands could write to: $(probed wrote)"
remote 'for f in /etc /usr/local/bin /var/lib/merkeb /run /dev/shm /root /home /var/tmp /tmp; do [ ! -e "$f/st-escape" ] || { echo "left behind: $f/st-escape"; exit 1; }; done' \
    || die "the MySQL dump's commands left a file on the server"
[ "$(probed user)" = "st_both_mysql" ] || die "the MySQL dump was loaded as: $(probed user)"
[ "$(probed others)" = "0" ] || die "the MySQL dump could see $(probed others) database(s) that are not its own"
[ "$(probed file)" = "refused" ] || die "the MySQL dump could read a file of the server"
[ "$(maria "SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE schema_name = 'st_escape'")" = "0" ] \
    || die "the MySQL dump could create a database"
[ "$(maria "SELECT COUNT(*) FROM mysql.user WHERE user = 'st_made'")" = "0" ] || die "the MySQL dump could create a user"
# The other database is as it was: its own password still opens it.
m db backup st_other_mysql || die "the other MySQL database cannot be backed up any more"
# Nothing the restore worked with is left.
[ "$(maria "SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE schema_name LIKE '%mkb%'")" = "0" ] \
    || die "the restore left its trial database behind"
[ "$(maria "SELECT COUNT(*) FROM mysql.user WHERE user LIKE '%mkb%'")" = "0" ] || die "the restore left its trial user behind"
remote '[ ! -e /var/lib/merkeb/agent/database-run ] && [ -z "$(systemctl list-units --all --plain --no-legend "merkeb-build-*")" ]' \
    || die "what loaded the MySQL dump was left behind"

# A file that is no MySQL dump changes nothing.
refused db restore st_both_mysql --file "$WORK/before.dump" --yes
expect "PostgreSQL dump"
expect "Nothing was changed"
printf 'not sql \000\001\002 at all\n' > "$WORK/garbage.bin"
refused db restore st_both_mysql --file "$WORK/garbage.bin" --yes
expect "Nothing was changed"
printf 'this is no SQL at all;\nnor is this;\n' > "$WORK/words.sql"
refused db restore st_both_mysql --file "$WORK/words.sql" --yes
expect "nothing in it could be loaded"
expect "Nothing was changed"
case "$(answer 18089 /)" in
    "mysql=2 "*) ;;
    *) die "a refused restore changed the MySQL database: $(answer 18089 /)" ;;
esac

# The backup from before all this: the table, its view and its trigger.
m db restore st_both_mysql --file "$WORK/mysql-before.sql.gz" --yes || die "the downloaded MySQL backup was not restored"
expect "now holds"
case "$said" in *"could not be applied"*) die "a backup of this very MySQL database did not load cleanly" ;; esac
[ "$(answer 18089 /)" = "mysql=1 shout=DEPLOYED! postgres=1 first=postgresql also=mysql" ] \
    || die "after restoring the MySQL backup the app answers: $(answer 18089 /)"
[ "$(maria "SELECT COUNT(*) FROM information_schema.TRIGGERS WHERE trigger_schema = 'st_both_mysql'")" = "1" ] \
    || die "the restore lost the trigger"
[ "$(maria "SELECT COUNT(*) FROM information_schema.TABLES WHERE table_schema = 'st_both_mysql' AND table_name = 'probe'")" = "0" ] \
    || die "the MySQL restore kept a table of what it replaced"
undo="$(printf '%s\n' "$said" | sed -n 's/.*db restore --backup \([0-9a-f]\{8\}\).*/\1/p' | head -n 1)"
[ -n "$undo" ] || die "the MySQL restore did not say how to undo it"
m db restore st_both_mysql --backup "$undo" --yes || die "the MySQL restore could not be undone"
case "$(answer 18089 /)" in
    "mysql=2 "*) ;;
    *) die "after undoing the MySQL restore the app answers: $(answer 18089 /)" ;;
esac
m db restore st_both_mysql --file "$WORK/mysql-before.sql.gz" --yes || die "the MySQL backup was not restored a second time"
[ "$(answer 18089 /)" = "mysql=1 shout=DEPLOYED! postgres=1 first=postgresql also=mysql" ] \
    || die "in the end the app with two databases answers: $(answer 18089 /)"

# A second release: both databases are copied before its release command
# runs, and both are still the app's.
echo '# again' >> "$BOTH/server.py"
inside "$BOTH" m deploy || die "the app with two databases did not deploy a second time"
[ "$(answer 18089 /)" = "mysql=2 shout=DEPLOYED! postgres=2 first=postgresql also=mysql" ] \
    || die "after its second release the app answers: $(answer 18089 /)"
m db backups st_both || die "could not list the backups of the PostgreSQL database"
expect "before v2 of st-both"
m db backups st_both_mysql || die "could not list the backups of the MySQL database"
expect "before v2 of st-both"
m db delete st_other_mysql --yes || die "the second MySQL database could not be deleted"
[ "$(maria "SELECT COUNT(*) FROM mysql.user WHERE user = 'st_other_mysql'")" = "0" ] \
    || die "the user of a deleted MySQL database is still there"
[ "$(maria "SELECT COUNT(*) FROM merkeb.owned WHERE name = 'st_other_mysql'")" = "0" ] \
    || die "a deleted MySQL database is still written down as merkeb's"

step "An app that asks for Redis gets one of its own"
# Whether this machine had a Redis before merkeb: one that was there stays.
had_redis="$(remote 'command -v redis-server || command -v valkey-server || true')"
CACHE="$WORK/st-cache"
mkdir -p "$CACHE"
cat > "$CACHE/server.py" <<'EOF'
import http.server, os, subprocess

CLIENT = 'c=redis-cli; command -v redis-cli >/dev/null 2>&1 || c=valkey-cli; exec "$c" -u "$REDIS_URL" --no-auth-warning "$@"'

def redis(*words):
    asked = subprocess.run(["sh", "-c", CLIENT, "sh", *words], capture_output=True, text=True)
    return asked.stdout.strip() if asked.returncode == 0 else "-"

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        env = os.environ
        same = env["REDIS_URL"].endswith("@%s:%s" % (env["REDIS_HOST"], env["REDIS_PORT"]))
        body = "deploys=%s greeting=%s url=%s names=%s database_url=%s" % (
            redis("GET", "deploys"),
            redis("GET", "greeting"),
            env["REDIS_URL"].split(":")[0],
            "agree" if same and env["REDIS_PASSWORD"] in env["REDIS_URL"] else "differ",
            "yes" if "DATABASE_URL" in env else "no")
        self.send_response(200)
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *args):
        pass

http.server.HTTPServer(("0.0.0.0", int(os.environ["PORT"])), Handler).serve_forever()
EOF
cat > "$CACHE/setup.sh" <<'EOF'
set -e
c=redis-cli; command -v redis-cli >/dev/null 2>&1 || c=valkey-cli
"$c" -u "$REDIS_URL" --no-auth-warning INCR deploys >/dev/null
"$c" -u "$REDIS_URL" --no-auth-warning SET greeting hello >/dev/null
EOF
cat > "$CACHE/merkeb.toml" <<'EOF'
name = "st-cache"
runtime = "system"
command = "python3 server.py"
release = "sh setup.sh"
database = "redis"
port = 18090
EOF
inside "$CACHE" m deploy || die "the app with Redis did not deploy"
expect "Creating the Redis database 'st_cache_redis'"
expect "Database 'st_cache_redis' is ready. The app is given its address as REDIS_URL"
# Redis is kept beside a database, not in the place of one.
CACHED="deploys=1 greeting=hello url=redis names=agree database_url=no"
[ "$(answer 18090 /)" = "$CACHED" ] || die "the app with Redis answers: $(answer 18090 /)"
m db list || die "could not list databases"
expect "st_cache_redis"
expect "redis"

# What is on the machine for a Redis database: its settings, a line of
# them, and a command put to it with or without its password.
conf_of() { remote "grep -l \"database '$1'\" /var/lib/merkeb/agent/redis/*/redis.conf" || true; }
set_of() { remote "sed -n 's/^$2 //p' '$(conf_of "$1")'" || true; }
redis_cli='c=redis-cli; command -v redis-cli >/dev/null 2>&1 || c=valkey-cli'
asked() { remote "$redis_cli; REDISCLI_AUTH='$(set_of "$1" requirepass)' \"\$c\" -h 127.0.0.1 -p '$(set_of "$1" port)' $2 2>&1" || true; }
# Wait until the app with Redis answers what it should.
cache_answers() {
    for _ in $(seq 1 40); do
        [ "$(answer 18090 /)" != "$1" ] || return 0
        sleep 1
    done
    return 1
}

port="$(set_of st_cache_redis port)"
[ -n "$port" ] || die "the Redis database has no settings on the machine"
# It listens to this machine only, wants its password, and is not the one
# the system starts for everybody.
remote "ss -ltnH | grep -E ':$port\b' | grep -vqE '127\.0\.0\.1:$port' && exit 1; ss -ltnH | grep -qE '127\.0\.0\.1:$port'" \
    || die "the Redis database does not listen on 127.0.0.1 alone: $(remote "ss -ltnH | grep $port" || true)"
case "$(remote "$redis_cli; \"\$c\" -h 127.0.0.1 -p $port GET greeting 2>&1" || true)" in
    *NOAUTH*) ;;
    *) die "the Redis database answers without its password" ;;
esac
[ "$(asked st_cache_redis 'GET greeting')" = "hello" ] || die "the Redis database does not answer with its password"
if [ -z "$had_redis" ]; then
    remote "! ss -ltnH | grep -qE ':6379\b'" || die "a Redis open to everybody was left running on port 6379"
fi
# It runs as a user of its own, and its password is not for others to read.
owner="$(remote "ps -o user:32= -p \"\$(ss -ltnpH | sed -n 's/.*:$port .*pid=\([0-9]*\).*/\1/p' | head -n 1)\"" || true)"
case "$owner" in
    mkb-*) ;;
    *) die "the Redis database runs as '$owner', not as a user of its own" ;;
esac
remote "! runuser -u nobody -- cat '$(conf_of st_cache_redis)' >/dev/null 2>&1" \
    || die "the settings of the Redis database, password included, can be read by anybody"
# Whoever has the password can ask Redis to write its files elsewhere:
# the old way from a Redis to the machine it runs on. There is nowhere.
data="$(set_of st_cache_redis dir)"
for target in /etc /usr/local/bin /root /var/lib/merkeb /var/spool/cron; do
    asked st_cache_redis "CONFIG SET dir $target" >/dev/null
    asked st_cache_redis "CONFIG SET dbfilename st-escape" >/dev/null
    asked st_cache_redis "SAVE" >/dev/null
    remote "[ ! -e $target/st-escape ]" || die "the Redis database wrote a file into $target"
done
asked st_cache_redis "CONFIG SET dir $data" >/dev/null
asked st_cache_redis "CONFIG SET dbfilename dump.rdb" >/dev/null
asked st_cache_redis "SAVE" >/dev/null
[ "$(asked st_cache_redis 'CONFIG GET dir' | tail -n 1)" = "$data" ] || die "the Redis database is not back in its own directory"

# Killed, it comes back by itself with what it held.
sleep 2
remote "kill -9 \"\$(ss -ltnpH | sed -n 's/.*:$port .*pid=\([0-9]*\).*/\1/p' | head -n 1)\""
cache_answers "$CACHED" || die "after its Redis was killed the app answers: $(answer 18090 /)"

step "A Redis database is backed up and restored"
m db backup st_cache_redis --download "$WORK/redis-before.rdb" || die "the Redis backup could not be downloaded"
[ "$(head -c 5 "$WORK/redis-before.rdb")" = "REDIS" ] || die "the Redis backup is not a snapshot"
# A second release: its release command counts one more, after a copy.
echo '# again' >> "$CACHE/server.py"
inside "$CACHE" m deploy || die "the app with Redis did not deploy a second time"
MOVED="deploys=2 greeting=hello url=redis names=agree database_url=no"
[ "$(answer 18090 /)" = "$MOVED" ] || die "after its second release the app with Redis answers: $(answer 18090 /)"
m db backups st_cache_redis || die "could not list the backups of the Redis database"
expect "before v2 of st-cache"

# What is no snapshot is refused before anything is stopped: SQL, a dump
# of another kind of database, and a snapshot that breaks off.
refused db restore st_cache_redis --file "$WORK/words.sql" --yes
expect "is not a Redis dump"
expect "Nothing was changed"
refused db restore st_cache_redis --file "$WORK/mysql-before.sql.gz" --yes
expect "is not a Redis dump"
head -c 40 "$WORK/redis-before.rdb" > "$WORK/redis-cut.rdb"
refused db restore st_cache_redis --file "$WORK/redis-cut.rdb" --yes
expect "is not a snapshot this server's Redis can read"
expect "Nothing was changed"
[ "$(answer 18090 /)" = "$MOVED" ] || die "a refused restore changed the Redis database: $(answer 18090 /)"
# And a snapshot is not taken for a dump of the other kinds.
refused db restore st_both --file "$WORK/redis-before.rdb" --yes
expect "Nothing was changed"
refused db restore st_both_mysql --file "$WORK/redis-before.rdb" --yes
expect "Nothing was changed"

m db restore st_cache_redis --file "$WORK/redis-before.rdb" --yes || die "the Redis backup was not restored"
cache_answers "$CACHED" || die "after the Redis restore the app answers: $(answer 18090 /)"
undo="$(printf '%s\n' "$said" | sed -n 's/.*db restore --backup \([0-9a-f]\{8\}\).*/\1/p' | head -n 1)"
[ -n "$undo" ] || die "the Redis restore did not say how to undo it"
m db restore st_cache_redis --backup "$undo" --yes || die "the Redis restore could not be undone"
cache_answers "$MOVED" || die "after undoing the Redis restore the app answers: $(answer 18090 /)"
# What was restored is kept like anything else: every write is logged
# again, so it is still there after the server is killed.
[ "$(set_of st_cache_redis appendonly)" = "yes" ] || die "after a restore the Redis database no longer logs its writes"
asked st_cache_redis "SET after-restore kept" >/dev/null
sleep 2
remote "kill -9 \"\$(ss -ltnpH | sed -n 's/.*:$port .*pid=\([0-9]*\).*/\1/p' | head -n 1)\""
cache_answers "$MOVED" || die "after a restore and a kill the app with Redis answers: $(answer 18090 /)"
[ "$(asked st_cache_redis 'GET after-restore')" = "kept" ] || die "a write made after a restore was lost when Redis was killed"

# One whose service and user are gone, as after merkeb was taken off the
# machine with the data kept and set up again, is given them back.
unit="$(remote "systemctl list-units --plain --no-legend 'merkeb-redis-*' | awk '{print \$1}' | head -n 1")"
remote "systemctl disable --now '$unit' >/dev/null 2>&1; rm -f '/etc/systemd/system/$unit'; systemctl daemon-reload; userdel '$owner'"
cache_answers "$MOVED" || die "a Redis database that lost its service did not come back: $(answer 18090 /)"
[ "$(asked st_cache_redis 'GET after-restore')" = "kept" ] || die "a Redis database that lost its service came back without its data"

# A second one is another server: its own port, its own password, and
# nothing of the first in it. Deleted, nothing of it is left.
m db create st_other_redis --engine redis || die "a second Redis database could not be created"
other_port="$(set_of st_other_redis port)"
[ -n "$other_port" ] && [ "$other_port" != "$port" ] || die "two Redis databases share the port '$other_port'"
[ "$(set_of st_other_redis requirepass)" != "$(set_of st_cache_redis requirepass)" ] || die "two Redis databases share a password"
[ "$(asked st_other_redis 'DBSIZE')" = "0" ] || die "a new Redis database is not empty: $(asked st_other_redis 'DBSIZE')"
other_dir="$(dirname "$(conf_of st_other_redis)")"
m db delete st_other_redis --yes || die "the second Redis database could not be deleted"
remote "[ ! -e '$other_dir' ] && ! ss -ltnH | grep -qE ':$other_port\b' && [ \"\$(systemctl list-units --all --plain --no-legend 'merkeb-redis-*' | grep -vc not-found)\" = 1 ] && [ \"\$(ls /etc/systemd/system/merkeb-redis-*.service | wc -l)\" = 1 ]" \
    || die "a deleted Redis database left its files, its service or its port behind"
[ "$(answer 18090 /)" = "$MOVED" ] || die "deleting another Redis database changed this one: $(answer 18090 /)"

step "An app that asks for MongoDB gets a database in merkeb's own MongoDB"
DOCS="$WORK/st-docs"
mkdir -p "$DOCS"
cat > "$DOCS/server.py" <<'EOF'
import http.server, os, subprocess

SHELL = "/usr/local/lib/merkeb/mongodb/bin/mongosh"

def mongo(script):
    asked = subprocess.run([SHELL, os.environ["MONGODB_URI"], "--quiet", "--norc", "--eval", script],
                           capture_output=True, text=True)
    return asked.stdout.strip() if asked.returncode == 0 else "-"

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        env = os.environ
        same = all(env[name] == env["MONGODB_URI"] for name in ("MONGO_URL", "MONGO_URI", "DATABASE_URL"))
        body = "visits=%s first=%s names=%s" % (
            mongo("print(db.visits.countDocuments())"),
            env["DATABASE_URL"].split(":")[0],
            "agree" if same and env["MONGODB_DATABASE"] == env["MONGODB_USER"] else "differ")
        self.send_response(200)
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *args):
        pass

http.server.HTTPServer(("0.0.0.0", int(os.environ["PORT"])), Handler).serve_forever()
EOF
cat > "$DOCS/setup.sh" <<'EOF'
set -e
/usr/local/lib/merkeb/mongodb/bin/mongosh "$MONGODB_URI" --quiet --norc --eval '
  db.visits.insertOne({ at: new Date() });
  db.visits.createIndex({ at: 1 }, { name: "by_time" });'
EOF
cat > "$DOCS/merkeb.toml" <<'EOF'
name = "st-docs"
runtime = "system"
command = "python3 server.py"
release = "sh setup.sh"
database = "mongodb"
port = 18091
EOF
inside "$DOCS" m deploy || die "the app with MongoDB did not deploy"
expect "Creating the MongoDB database 'st_docs_mongodb'"
expect "Database 'st_docs_mongodb' is ready. The app is given its address as DATABASE_URL and as MONGODB_URI"
# Wait until the app with MongoDB answers what it should: its shell
# takes a moment to start.
docs_answer() {
    for _ in $(seq 1 40); do
        [ "$(answer 18091 /)" != "$1" ] || return 0
        sleep 1
    done
    return 1
}
ONCE="visits=1 first=mongodb names=agree"
docs_answer "$ONCE" || die "the app with MongoDB answers: $(answer 18091 /)"
m db list || die "could not list databases"
expect "st_docs_mongodb"
expect "mongodb"

# Put a script to MongoDB on the machine: as merkeb's own user, as the
# user of a database, or as nobody.
mongosh=/usr/local/lib/merkeb/mongodb/bin/mongosh
mongo_port="$(remote "sed -n 's/^port=//p' /etc/merkeb/mongodb")"
[ -n "$mongo_port" ] || die "MongoDB's settings are not on the machine"
as_merkeb() {
    remote "MERKEB_URI=\"mongodb://merkeb:\$(sed -n 's/^password=//p' /etc/merkeb/mongodb)@127.0.0.1:$mongo_port/admin\" $mongosh --nodb --quiet --norc --eval 'const server = new Mongo(process.env.MERKEB_URI); $1'" || true
}
as_user() { remote "MERKEB_URI='$1' $mongosh --nodb --quiet --norc --eval 'const server = new Mongo(process.env.MERKEB_URI); $2'"; }
docs_uri="$(cd "$WORK" && "$MERKEB" db url st_docs_mongodb 2>/dev/null </dev/null | grep -o 'mongodb://[^ ]*' | head -n 1)"
[ -n "$docs_uri" ] || die "merkeb did not say where the MongoDB database is"

# It listens to this machine only, and lets nobody in without a password.
remote "ss -ltnH | grep -E ':$mongo_port\b' | grep -vqE '127\.0\.0\.1:$mongo_port' && exit 1; ss -ltnH | grep -qE '127\.0\.0\.1:$mongo_port'" \
    || die "MongoDB does not listen on 127.0.0.1 alone: $(remote "ss -ltnH | grep $mongo_port" || true)"
if remote "$mongosh --host 127.0.0.1 --port $mongo_port --quiet --norc --eval 'print(db.getSiblingDB(\"st_docs_mongodb\").visits.countDocuments())'" >/dev/null 2>&1; then
    die "MongoDB answers without a login"
fi
# The user of a database reads and writes that database, and nothing else:
# not what merkeb keeps, not another database, not the users.
[ "$(as_user "$docs_uri" 'print(server.getDB("st_docs_mongodb").visits.countDocuments())')" = "1" ] \
    || die "the user of the MongoDB database cannot read it"
for reach in \
    'server.getDB("merkeb").owned.find().toArray()' \
    'server.getDB("admin").system.users.find().toArray()' \
    'server.getDB("st_stranger").things.insertOne({ a: 1 })' \
    'server.getDB("st_docs_mongodb").createUser({ user: "st_made", pwd: "x", roles: [{ role: "readWrite", db: "st_stranger" }] })' \
    'server.getDB("admin").runCommand({ listDatabases: 1 }).databases.forEach((d) => { if (d.name !== "st_docs_mongodb") throw new Error("sees " + d.name); }); throw new Error("only its own")'; do
    said_reach="$(as_user "$docs_uri" "$reach" 2>&1)" && die "the user of a MongoDB database got through with: $reach"
    case "$said_reach" in
        *"not authorized"* | *"requires authentication"* | *"only its own"* | *"Unauthorized"*) ;;
        *) die "the user of a MongoDB database was turned down for another reason ($reach): $said_reach" ;;
    esac
done
# Apps get transactions: MongoDB gives them to a replica set only.
[ "$(as_user "$docs_uri" 'const session = server.startSession(); session.startTransaction(); session.getDatabase("st_docs_mongodb").visits.insertOne({ undone: true }); session.abortTransaction(); print(server.getDB("st_docs_mongodb").visits.countDocuments())' 2>&1 | tail -n 1)" = "1" ] \
    || die "an app cannot use a transaction in its MongoDB database"
# It runs as a user of its own, and its password is not for others to read.
mongo_owner="$(remote "ps -o user:32= -p \"\$(ss -ltnpH | sed -n 's/.*:$mongo_port .*pid=\([0-9]*\).*/\1/p' | head -n 1)\"" || true)"
[ "$mongo_owner" = "merkeb-mongodb" ] || die "MongoDB runs as '$mongo_owner', not as a user of its own"
remote "! runuser -u nobody -- cat /etc/merkeb/mongodb >/dev/null 2>&1 && ! runuser -u nobody -- ls /var/lib/merkeb/mongodb >/dev/null 2>&1" \
    || die "MongoDB's password or its files can be read by anybody"

# Killed, it comes back by itself with what it held.
remote "kill -9 \"\$(ss -ltnpH | sed -n 's/.*:$mongo_port .*pid=\([0-9]*\).*/\1/p' | head -n 1)\""
docs_answer "$ONCE" || die "after MongoDB was killed the app answers: $(answer 18091 /)"

step "A MongoDB database is backed up and restored"
m db backup st_docs_mongodb --download "$WORK/mongo-before.archive.gz" || die "the MongoDB backup could not be downloaded"
[ "$(gzip -dc "$WORK/mongo-before.archive.gz" | head -c 4 | od -An -tx1 | tr -d ' \n')" = "6de29981" ] \
    || die "the MongoDB backup is not a gzipped archive of mongodump"
# A second release: its release command counts one more, after a copy.
echo '# again' >> "$DOCS/server.py"
inside "$DOCS" m deploy || die "the app with MongoDB did not deploy a second time"
TWICE="visits=2 first=mongodb names=agree"
docs_answer "$TWICE" || die "after its second release the app with MongoDB answers: $(answer 18091 /)"
m db backups st_docs_mongodb || die "could not list the backups of the MongoDB database"
expect "before v2 of st-docs"

# What is no archive is refused, and so is one that breaks off: it is
# tried out beside the database first.
refused db restore st_docs_mongodb --file "$WORK/words.sql" --yes
expect "is not a MongoDB dump"
expect "Nothing was changed"
refused db restore st_docs_mongodb --file "$WORK/redis-before.rdb" --yes
expect "is not a MongoDB dump"
{ printf '\155\342\231\201'; head -c 300 /dev/urandom; } | gzip > "$WORK/mongo-broken.archive.gz"
refused db restore st_docs_mongodb --file "$WORK/mongo-broken.archive.gz" --yes
expect "could not be loaded"
expect "Nothing was changed"
docs_answer "$TWICE" || die "a refused restore changed the MongoDB database: $(answer 18091 /)"
# And an archive is not taken for a dump of the other kinds.
refused db restore st_both --file "$WORK/mongo-before.archive.gz" --yes
expect "Nothing was changed"
refused db restore st_cache_redis --file "$WORK/mongo-before.archive.gz" --yes
expect "is not a Redis dump"

m db restore st_docs_mongodb --file "$WORK/mongo-before.archive.gz" --yes || die "the MongoDB backup was not restored"
docs_answer "$ONCE" || die "after the MongoDB restore the app answers: $(answer 18091 /)"
[ "$(as_merkeb 'print(server.getDB("st_docs_mongodb").visits.getIndexes().map((i) => i.name).sort().join(","))')" = "_id_,by_time" ] \
    || die "the MongoDB restore lost an index"
undo="$(printf '%s\n' "$said" | sed -n 's/.*db restore --backup \([0-9a-f]\{8\}\).*/\1/p' | head -n 1)"
[ -n "$undo" ] || die "the MongoDB restore did not say how to undo it"
m db restore st_docs_mongodb --backup "$undo" --yes || die "the MongoDB restore could not be undone"
docs_answer "$TWICE" || die "after undoing the MongoDB restore the app answers: $(answer 18091 /)"

# A dump from elsewhere: of a database with another name, not gzipped,
# with a second collection. It goes into this database all the same.
as_merkeb 'const there = server.getDB("st_elsewhere"); there.visits.insertMany([{ n: 1 }, { n: 2 }, { n: 3 }]); there.extra.insertOne({ kept: true })' >/dev/null
remote "umask 077; printf 'uri: \"mongodb://merkeb:%s@127.0.0.1:$mongo_port/?authSource=admin\"\n' \"\$(sed -n 's/^password=//p' /etc/merkeb/mongodb)\" > /root/st-mongo-login; /usr/local/lib/merkeb/mongodb/bin/mongodump --config=/root/st-mongo-login --db=st_elsewhere --archive=/root/st-elsewhere.archive --quiet; rm -f /root/st-mongo-login" \
    || die "could not make a MongoDB dump of another database"
remote "base64 -w0 /root/st-elsewhere.archive; rm -f /root/st-elsewhere.archive" | base64 -d > "$WORK/mongo-elsewhere.archive"
as_merkeb 'server.getDB("st_elsewhere").dropDatabase()' >/dev/null
m db restore st_docs_mongodb --file "$WORK/mongo-elsewhere.archive" --yes || die "the MongoDB dump from elsewhere was not restored"
docs_answer "visits=3 first=mongodb names=agree" || die "after the dump from elsewhere the app answers: $(answer 18091 /)"
[ "$(as_merkeb 'print(server.getDB("st_docs_mongodb").extra.countDocuments() + ":" + server.getDB("admin").runCommand({ listDatabases: 1 }).databases.map((d) => d.name).filter((n) => n === "st_elsewhere" || n.includes("_mkb_")).length)')" = "1:0" ] \
    || die "the dump from elsewhere went somewhere else, or a restore left its working copy behind"
undo="$(printf '%s\n' "$said" | sed -n 's/.*db restore --backup \([0-9a-f]\{8\}\).*/\1/p' | head -n 1)"
m db restore st_docs_mongodb --backup "$undo" --yes || die "the second MongoDB restore could not be undone"
docs_answer "$TWICE" || die "in the end the app with MongoDB answers: $(answer 18091 /)"
[ "$(as_merkeb 'print(server.getDB("st_docs_mongodb").getCollectionNames().sort().join(","))')" = "visits" ] \
    || die "a MongoDB restore kept a collection of what it replaced"
[ "$(as_merkeb 'print(server.getDB("admin").system.users.countDocuments({ user: /_mkb_/ }))')" = "0" ] \
    || die "a MongoDB restore left its working user behind"

# A second one has its own user, and a name is one kind of database only.
m db create st_other_mongodb --engine mongodb || die "a second MongoDB database could not be created"
refused db create st_other_mongodb --engine postgres
expect "is a MongoDB one"
other_uri="$(cd "$WORK" && "$MERKEB" db url st_other_mongodb 2>/dev/null </dev/null | grep -o 'mongodb://[^ ]*' | head -n 1)"
said_reach="$(as_user "$other_uri" 'server.getDB("st_docs_mongodb").visits.find().toArray()' 2>&1)" \
    && die "the user of one MongoDB database reads another"
case "$said_reach" in *"not authorized"*) ;; *) die "one MongoDB database was closed to another's user for another reason: $said_reach" ;; esac
m db delete st_other_mongodb --yes || die "the second MongoDB database could not be deleted"
[ "$(as_merkeb 'print(server.getDB("admin").system.users.countDocuments({ user: "st_other_mongodb" }) + ":" + server.getDB("merkeb").owned.countDocuments({ _id: "st_other_mongodb" }))')" = "0:0" ] \
    || die "a deleted MongoDB database left its user behind, or is still written down as merkeb's"

# A newer merkeb brings a newer MongoDB of the same line: the programs
# are replaced and the data is as it was. One of another line is left be.
remote "echo '9.0.0 0 0' > /usr/local/lib/merkeb/mongodb/version; /usr/local/lib/merkeb/install-mongodb" \
    || die "MongoDB could not be brought up to date"
[ "$(remote 'cut -d" " -f1 /usr/local/lib/merkeb/mongodb/version')" != "9.0.0" ] || die "bringing MongoDB up to date changed nothing"
docs_answer "$TWICE" || die "after MongoDB was brought up to date the app answers: $(answer 18091 /)"
kept_version="$(remote 'cat /usr/local/lib/merkeb/mongodb/version')"
if remote "echo '8.0.1 0 0' > /usr/local/lib/merkeb/mongodb/version; /usr/local/lib/merkeb/install-mongodb" >/dev/null 2>"$WORK/mongo-line.txt"; then
    die "a MongoDB of another release line was replaced without a word"
fi
grep -q "release line" "$WORK/mongo-line.txt" || die "refusing another release line said: $(cat "$WORK/mongo-line.txt")"
remote "echo '$kept_version' > /usr/local/lib/merkeb/mongodb/version"
docs_answer "$TWICE" || die "a refused change of release line stopped MongoDB: $(answer 18091 /)"

# Its service gone, as after merkeb was taken off the machine with the
# data kept and set up again: it is given it back, on the same files.
remote "systemctl disable --now merkeb-mongodb >/dev/null 2>&1; rm -f /etc/systemd/system/merkeb-mongodb.service; systemctl daemon-reload"
for _ in $(seq 1 90); do
    [ "$(answer 18091 /)" != "$TWICE" ] || break
    sleep 2
done
[ "$(answer 18091 /)" = "$TWICE" ] || die "a MongoDB that lost its service did not come back: $(answer 18091 /)"

# ── An app from a Dockerfile ───────────────────────────────────────────────
step "A project with a Dockerfile is built and run as a container"
# Whether this machine had Podman before merkeb: one that was there stays.
had_podman="$(remote 'command -v podman || true')"
had_init="$(remote 'command -v catatonit || ls /usr/libexec/podman/catatonit /usr/lib/podman/catatonit 2>/dev/null || true')"
BOX="$WORK/st-box"
mkdir -p "$BOX"
cat > "$BOX/serve.py" <<'EOF'
import http.server, os, socket, sys, urllib.parse

def read(path):
    try:
        with open(path) as f:
            return f.read().strip()
    except OSError:
        return "-"

with open("/srv/kept/starts.txt", "a") as f:
    f.write("x\n")

def database():
    if "DATABASE_URL" not in os.environ:
        return "-"
    url = urllib.parse.urlparse(os.environ["DATABASE_URL"])
    try:
        socket.create_connection((url.hostname, url.port or 5432), timeout=3).close()
        return "reached"
    except Exception:
        return "-"

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        env = os.environ
        body = " ".join([
            "version=1",
            "user=%d" % os.getuid(),
            "stage=" + read("/srv/stage.txt"),
            "greeting=" + env.get("GREETING", "-"),
            "db=" + database(),
            "seed=" + read("/srv/kept/seed.txt"),
            "starts=%d" % len(read("/srv/kept/starts.txt").split()),
            "released=" + read("/srv/kept/released.txt"),
            "noted=" + read("/srv/kept/noted.txt"),
            "host=" + ("seen" if os.path.exists("/var/lib/merkeb") else "hidden"),
            "key=%d" % len(env.get("KEY", "").splitlines()),
            "tricky=" + ("whole" if env.get("TRICKY") == "a b=c # \"d\" $e 'f'" else "-"),
            "word=" + (sys.argv[1] if len(sys.argv) > 1 else "-"),
        ])
        self.send_response(200)
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *args):
        pass

http.server.HTTPServer(("0.0.0.0", int(os.environ["PORT"])), Handler).serve_forever()
EOF
echo 'echo yes > /srv/kept/released.txt' > "$BOX/setup.sh"
# An image named as Docker names it, built in two stages, that runs as a
# user of its own and says what it keeps and where it listens.
cat > "$BOX/Dockerfile" <<'EOF'
FROM python:3.12-alpine AS build
RUN echo built-in-a-stage > /stage.txt

FROM python:3.12-alpine
WORKDIR /srv
COPY --from=build /stage.txt /srv/stage.txt
COPY serve.py setup.sh ./
RUN adduser -D -u 1234 web \
    && mkdir -p /srv/kept \
    && echo from-the-image > /srv/kept/seed.txt \
    && chown -R web /srv/kept
ENV GREETING=from-the-image
USER web
VOLUME /srv/kept
EXPOSE 18092
ENTRYPOINT ["python3"]
CMD ["serve.py"]
EOF
# Where its database is on the computer it was written on.
echo 'DATABASE_URL=postgres://localhost:5432/dev' > "$BOX/.env.example"

# Nothing says how to deploy it: the Dockerfile is found, and read.
inside "$BOX" m deploy || die "the project with a Dockerfile did not deploy"
expect "for a Dockerfile project"
expect "Building the image from Dockerfile"
grep -qx 'dockerfile = "Dockerfile"' "$BOX/merkeb.toml" || die "merkeb.toml does not name the Dockerfile: $(cat "$BOX/merkeb.toml")"
grep -qx 'port = 18092' "$BOX/merkeb.toml" || die "the port the Dockerfile exposes was not taken: $(cat "$BOX/merkeb.toml")"
grep -qx 'persist = \["/srv/kept"\]' "$BOX/merkeb.toml" || die "the volume of the Dockerfile is not kept: $(cat "$BOX/merkeb.toml")"
grep -qx 'database = "postgres"' "$BOX/merkeb.toml" || die "the database of the project was not seen: $(cat "$BOX/merkeb.toml")"
# Where the app listens: the port its Dockerfile names, until it has none
# of its own.
BOX_PORT=18092
box() { answer "${2:-$BOX_PORT}" / | tr ' ' '\n' | sed -n "s/^$1=//p"; }
box_is() {
    local name
    for name in "$@"; do
        [ "$(box "${name%%=*}")" = "${name#*=}" ] || die "the container answers $(answer "$BOX_PORT" /), and not $name"
    done
}
# It runs as the image says, reaches its database on the server, sees
# nothing of the server, and keeps what the image put where it keeps.
box_is version=1 user=1234 stage=built-in-a-stage greeting=from-the-image db=reached \
    seed=from-the-image starts=1 released=- host=hidden key=0 word=-

# On the server it is a process of the app's unit, as a user from a range
# that is nobody's on this machine.
box_pid() { remote "pgrep -f '^python3 serve.py\$' | head -n 1" || true; }
# The port the container was told to listen on, and the same once only
# one container of the app is left.
box_port_now() {
    remote "tr '\\0' '\\n' < /proc/\$(pgrep -f '^python3 serve.py\$' | head -n 1)/environ 2>/dev/null | sed -n 's/^PORT=//p'" || true
}
box_port() {
    local port=""
    for _ in $(seq 1 40); do
        if [ "$(remote "pgrep -fc '^python3 serve.py\$'" || true)" = "1" ]; then
            port="$(box_port_now)"
            [ -z "$port" ] || break
        fi
        sleep 1
    done
    printf '%s' "$port"
}
pid="$(box_pid)"
[ -n "$pid" ] || die "the process of the container is not on the server"
owner="$(remote "stat -c %u /proc/$pid")"
[ "$owner" -ge 1879048192 ] || die "the container runs as user $owner of the server"
group="$(remote "sed -n 's/^0:://p' /proc/$pid/cgroup")"
case "$group" in
    *merkeb-app-*) ;;
    *) die "the container is not in the unit of its app: $group" ;;
esac
# Its images are in a store of merkeb's own, and in nobody else's.
box_podman() {
    remote "HOME=/root podman --root /var/lib/merkeb/containers/storage --runroot /run/merkeb/containers --tmpdir /run/merkeb/containers/libpod --storage-driver \"\$(sed -n 's/^driver=//p' /etc/merkeb/containers)\" $1" || true
}
box_app="$(sed -n 's/^id = "\(.*\)"$/\1/p' "$BOX/merkeb.toml")"
box_id="$(printf '%s' "$box_app" | tr -d -)"
[ -n "$box_id" ] || die "merkeb.toml of the container app has no id"
[ "$(box_podman "images --format '{{.Repository}}'" | grep -c "^localhost/merkeb/$box_id\$")" = "1" ] \
    || die "the image is not in merkeb's store: $(box_podman 'images')"
[ "$(remote "HOME=/root podman images --format '{{.Repository}}' 2>/dev/null | grep -c '^localhost/merkeb/' || true")" = "0" ] \
    || die "an image of merkeb's is in the store of the server's own Podman"

# The second release: a memory limit, variables that are awkward to hand
# over, a release command and a job, each run in a container of the image.
sed -i.bak 's/version=1/version=2/' "$BOX/serve.py" && rm -f "$BOX/serve.py.bak"
cat > "$BOX/merkeb.toml" <<EOF
name = "st-box"
dockerfile = "Dockerfile"
release = "sh setup.sh"
port = 18092
memory = 64
stop_timeout = 30
persist = ["/srv/kept"]
database = "postgres"
id = "$box_app"

[env]
KEY = "one\ntwo\nthree"
TRICKY = "a b=c # \"d\" \$e 'f'"

[jobs.note]
schedule = "@yearly"
command = "echo \$MERKEB_JOB > /srv/kept/noted.txt"
EOF
inside "$BOX" m deploy || die "the second release of the container did not deploy"
expect "Running: sh setup.sh"
box_is version=2 user=1234 starts=2 released=yes seed=from-the-image key=3 tricky=whole greeting=from-the-image
pid="$(box_pid)"
limit="$(remote "cat /sys/fs/cgroup\$(sed -n 's/^0:://p' /proc/$pid/cgroup)/memory.max")"
[ "$limit" = "67108864" ] || die "the container may use $limit bytes of memory, not 64 MB"
inside "$BOX" m jobs run note || die "the job of the container app did not run"
box_is noted=note
inside "$BOX" m metrics >/dev/null || die "\`merkeb metrics\` failed for the container app"

# Stopping it does not take the 30 seconds it is given: the stop reaches
# the app, which is not the first process of its container.
stopped_at="$(date +%s)"
inside "$BOX" m restart || die "the container app did not restart"
for _ in $(seq 1 60); do
    [ "$(box starts)" != "3" ] || break
    sleep 1
done
took="$(( $(date +%s) - stopped_at ))"
box_is version=2 starts=3
box_slow=""
if [ "$took" -ge 25 ]; then
    box_slow="restarting the container took $took s: the stop did not reach the app"
    # What there is to go by.
    remote "cat /etc/merkeb/containers; podman --version; ls -l /usr/bin/catatonit /usr/libexec/podman /usr/lib/podman 2>&1; ps -eo pid,ppid,user,label,args | grep -E 'serve.py|catatonit|podman-init|/dev/init|conmon' | grep -v grep | cut -c1-260; grep -E '^Sig(Ign|Cgt|Blk)' /proc/\$(pgrep -f '^python3 serve.py\$' | head -n 1)/status; cat /var/lib/merkeb/agent/apps/$box_app/run/*.stop 2>&1 | head -n 40; dmesg 2>/dev/null | grep -i apparmor | tail -n 12" || true
fi

# With an address, and without a port of its own, a release is started
# beside the one before, which answers until the new one does. Then the
# address leads to the new one.
inside "$BOX" m domain add st-box.localhost || die "could not give the container app an address"
through_proxy() {
    remote "curl -sk --max-time 10 --resolve st-box.localhost:443:127.0.0.1 https://st-box.localhost/" | tr ' ' '\n' | sed -n 's/^version=//p' || true
}
for _ in $(seq 1 30); do
    [ "$(through_proxy)" != "2" ] || break
    sleep 1
done
[ "$(through_proxy)" = "2" ] || die "the container app does not answer at its address: '$(through_proxy)'"
sed -i.bak '/^port = /d; s/^memory = 64$/memory = 96/' "$BOX/merkeb.toml" && rm -f "$BOX/merkeb.toml.bak"
sed -i.bak 's/version=2/version=3/' "$BOX/serve.py" && rm -f "$BOX/serve.py.bak"
inside "$BOX" m deploy || die "the release beside the one before did not deploy"
BOX_PORT="$(box_port)"
[ -n "$BOX_PORT" ] && [ "$BOX_PORT" != "18092" ] || die "the release was not started beside the one before: port '$BOX_PORT'"
box_is version=3 released=yes key=3 seed=from-the-image
[ "$(status_of 18092 /)" != "200" ] || die "the release before still answers on its port"
for _ in $(seq 1 30); do
    [ "$(through_proxy)" != "3" ] || break
    sleep 1
done
[ "$(through_proxy)" = "3" ] || die "the address of the container app leads to: '$(through_proxy)'"

# Back to the release before: its image is still here.
inside "$BOX" m rollback || die "the container app did not go back a release"
BOX_PORT="$(box_port)"
for _ in $(seq 1 30); do
    [ "$(box version)" != "2" ] || break
    sleep 1
    BOX_PORT="$(box_port)"
done
box_is version=2 released=yes key=3

[ -z "$box_slow" ] || die "$box_slow"

# A Dockerfile that does not build changes nothing.
cp "$BOX/Dockerfile" "$WORK/Dockerfile.good"
echo 'RUN echo this image does not build; exit 7' >> "$BOX/Dockerfile"
if inside "$BOX" m deploy; then die "a Dockerfile that does not build was deployed"; fi
expect "this image does not build"
expect "build of the image failed"
box_is version=2 released=yes
cp "$WORK/Dockerfile.good" "$BOX/Dockerfile"
# One that is not there is said to be missing.
sed -i.bak 's/^dockerfile = .*/dockerfile = "Nowhere"/' "$BOX/merkeb.toml"
if inside "$BOX" m deploy; then die "a Dockerfile that is not there was deployed"; fi
expect "names 'Nowhere', and there is no such file in the project"
mv -f "$BOX/merkeb.toml.bak" "$BOX/merkeb.toml"
refused_in_box() {
    printf '%s\n' "$1" > "$BOX/merkeb.toml.try"
    cat "$BOX/merkeb.toml" >> "$BOX/merkeb.toml.try"
    cp "$BOX/merkeb.toml" "$BOX/merkeb.toml.good"
    mv -f "$BOX/merkeb.toml.try" "$BOX/merkeb.toml"
    if inside "$BOX" m deploy; then die "a Dockerfile with '$1' was deployed"; fi
    mv -f "$BOX/merkeb.toml.good" "$BOX/merkeb.toml"
}
refused_in_box 'build = "make"'
expect 'has both `dockerfile` and `build`'
box_is version=2

# The images of releases that are gone are gone with them.
kept=""
for _ in $(seq 1 30); do
    kept="$(box_podman "images --format '{{.Repository}}'" | grep -c "^localhost/merkeb/$box_id\$" || true)"
    here="$(remote "ls /var/lib/merkeb/agent/apps/$box_app/releases | grep -c . || true")"
    [ "$kept" != "$here" ] || break
    sleep 1
done
[ "$kept" = "$here" ] && [ "$kept" -ge 1 ] || die "the app has $here releases on the server and $kept images"

# A second app of the same project, started with a command of its own in
# place of what the image starts. Deleting it takes its image, its
# containers and what it kept, and leaves the first app's alone.
BOX2="$WORK/st-box2"
mkdir -p "$BOX2"
cp "$BOX/serve.py" "$BOX/setup.sh" "$BOX/Dockerfile" "$BOX2/"
cat > "$BOX2/merkeb.toml" <<'EOF'
name = "st-box2"
dockerfile = "Dockerfile"
command = "exec python3 serve.py two"
port = 18093
persist = ["/srv/kept"]
EOF
inside "$BOX2" m deploy || die "the second container app did not deploy"
[ "$(box word 18093)" = "two" ] && [ "$(box starts 18093)" = "1" ] && [ "$(box db 18093)" = "-" ] \
    || die "the second container app answers: $(answer 18093 /)"
box2_id="$(sed -n 's/^id = "\(.*\)"$/\1/p' "$BOX2/merkeb.toml" | tr -d -)"
of_box2() {
    printf '%s %s %s' \
        "$(box_podman "images --format '{{.Repository}}'" | grep -c "$box2_id" || true)" \
        "$(box_podman "ps --all --format '{{.Labels}}'" | grep -c "$box2_id" || true)" \
        "$(box_podman "volume ls --format '{{.Name}}'" | grep -c "$box2_id" || true)"
}
[ "$(of_box2)" = "1 1 1" ] || die "the second container app has (images, containers, volumes): $(of_box2)"
inside "$BOX2" m delete --yes || die "could not delete the second container app"
for _ in $(seq 1 30); do
    [ "$(of_box2)" != "0 0 0" ] || break
    sleep 1
done
[ "$(of_box2)" = "0 0 0" ] || die "a deleted container app left (images, containers, volumes): $(of_box2)"
[ "$(box_podman "volume ls --format '{{.Name}}'" | grep -c "$box_id" || true)" = "1" ] \
    || die "deleting one container app took what another kept"
box_is version=2 released=yes seed=from-the-image

# The container is killed: the app is started again, with what it kept.
before="$(box starts)"
remote "kill -9 $(box_pid)"
for _ in $(seq 1 40); do
    [ "$(box starts)" != "$((before + 1))" ] || break
    sleep 1
done
[ "$(box starts)" = "$((before + 1))" ] || die "a container that was killed did not come back: $(answer 18092 /)"

# ── An image that is not for everybody ─────────────────────────────────────
step "A Dockerfile that starts from a private image is built once the app is logged in at its registry"
# A registry on the machine that lets nobody in without its one login. It
# holds one image, of one file.
REGISTRY="$WORK/st-registry"
mkdir -p "$REGISTRY"
registry_pass='st pass?>&word'
cat > "$REGISTRY/server.py" <<'EOF'
import base64, hashlib, io, json, os, tarfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

WORD = b"kept-in-a-private-image\n"
layer = io.BytesIO()
with tarfile.open(fileobj=layer, mode="w") as tar:
    info = tarfile.TarInfo("word.txt")
    info.size = len(WORD)
    info.mode = 0o644
    tar.addfile(info, io.BytesIO(WORD))
layer = layer.getvalue()


def digest(content):
    return "sha256:" + hashlib.sha256(content).hexdigest()


arch = {"x86_64": "amd64", "aarch64": "arm64"}.get(os.uname().machine, "amd64")
config = json.dumps(
    {
        "architecture": arch,
        "os": "linux",
        "config": {},
        "rootfs": {"type": "layers", "diff_ids": [digest(layer)]},
    }
).encode()
manifest = json.dumps(
    {
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": digest(config),
            "size": len(config),
        },
        "layers": [
            {
                "mediaType": "application/vnd.oci.image.layer.v1.tar",
                "digest": digest(layer),
                "size": len(layer),
            }
        ],
    }
).encode()
BLOBS = {digest(config): config, digest(layer): layer}
WANTED = "Basic " + base64.b64encode(("st-puller:" + os.environ["PASS"]).encode()).decode()
seen = []


class Handler(BaseHTTPRequestHandler):
    def reply(self, status, body=b"", kind="application/json", more=()):
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Docker-Distribution-Api-Version", "registry/2.0")
        for name, value in more:
            self.send_header(name, value)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def do_GET(self):
        if self.path == "/":
            return self.reply(200, b"registry\n", "text/plain")
        if self.path == "/seen":
            return self.reply(200, ("\n".join(seen) + "\n").encode(), "text/plain")
        given = self.headers.get("Authorization")
        if given != WANTED:
            seen.append("refused " + ("nobody" if given is None else "a wrong login"))
            return self.reply(
                401,
                json.dumps({"errors": [{"code": "UNAUTHORIZED", "message": "authentication required"}]}).encode(),
                more=[("WWW-Authenticate", 'Basic realm="st"')],
            )
        seen.append("let in st-puller")
        if self.path == "/v2/":
            return self.reply(200, b"{}")
        if self.path.startswith("/v2/st/base/manifests/"):
            return self.reply(
                200,
                manifest,
                "application/vnd.oci.image.manifest.v1+json",
                [("Docker-Content-Digest", digest(manifest))],
            )
        if self.path.startswith("/v2/st/base/blobs/"):
            blob = BLOBS.get(self.path.rsplit("/", 1)[1])
            if blob is not None:
                return self.reply(200, blob, "application/octet-stream", [("Docker-Content-Digest", digest(blob))])
        self.reply(404, json.dumps({"errors": [{"code": "NAME_UNKNOWN", "message": "not here"}]}).encode())

    do_HEAD = do_GET

    def log_message(self, *args):
        pass


ThreadingHTTPServer(("0.0.0.0", int(os.environ["PORT"])), Handler).serve_forever()
EOF
cat > "$REGISTRY/merkeb.toml" <<EOF
name = "st-registry"
command = "python3 server.py"
port = 18500

[env]
PASS = "$registry_pass"
EOF
inside "$REGISTRY" m deploy || die "the registry of the test did not deploy"
[ "$(answer 18500 /)" = "registry" ] || die "the registry of the test does not answer"
# It speaks plain HTTP, which a registry is trusted with only when the
# machine says so.
remote "cp /etc/merkeb/registries.conf /etc/merkeb/registries.conf.st && printf '\n[[registry]]\nlocation = \"localhost:18500\"\ninsecure = true\n' >> /etc/merkeb/registries.conf"

PRIVATE="$WORK/st-private"
mkdir -p "$PRIVATE"
cat > "$PRIVATE/Dockerfile" <<'EOF'
FROM localhost:18500/st/base:latest AS private

FROM python:3.12-alpine
COPY --from=private /word.txt /srv/word.txt
COPY server.py /srv/server.py
WORKDIR /srv
EXPOSE 18093
CMD ["python3", "server.py"]
EOF
cat > "$PRIVATE/server.py" <<'EOF'
import http.server

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(open("word.txt", "rb").read())

    def log_message(self, *args):
        pass

http.server.HTTPServer(("0.0.0.0", 18093), Handler).serve_forever()
EOF
cat > "$PRIVATE/merkeb.toml" <<'EOF'
name = "st-private"
dockerfile = "Dockerfile"
port = 18093
EOF
# Not logged in: the registry refuses, and it is said what to do about it.
if inside "$PRIVATE" m deploy; then die "a private image was fetched without a login"; fi
expect "build of the image failed"
expect "The registry localhost:18500 did not let the server in"
expect 'log the app in with `merkeb registry login localhost:18500`'
inside "$PRIVATE" m registry list || die "\`merkeb registry list\` failed"
expect "logged in at no registry"
# A registry is named by its host.
if inside "$PRIVATE" m registry login localhost:18500/st/base --username st-puller; then
    die "a login was kept for something that is no registry"
fi
expect "is not the name of a registry"
# A login that is wrong is kept, and is said to be the trouble.
MERKEB_REGISTRY_PASSWORD='not it' inside "$PRIVATE" m registry login localhost:18500 --username st-puller \
    || die "\`merkeb registry login\` failed"
if inside "$PRIVATE" m deploy; then die "a private image was fetched with a wrong login"; fi
expect "The login the app has there was not taken"
# The right one, handed over on standard input.
said="$(cd "$PRIVATE" && printf '%s\n' "$registry_pass" | "$MERKEB" registry login LOCALHOST:18500 -u st-puller --password-stdin 2>&1)" \
    || die "\`merkeb registry login --password-stdin\` failed: $said"
printf '%s\n' "$said" | sed 's/^/    /'
expect "Logged in at localhost:18500"
inside "$PRIVATE" m deploy || die "the app did not deploy once it was logged in at the registry"
[ "$(answer 18093 /)" = "kept-in-a-private-image" ] \
    || die "the app does not have what is in the private image: $(answer 18093 /)"
seen="$(answer 18500 /seen)"
case "$seen" in
    *"refused nobody"*"refused a wrong login"*"let in st-puller"*) ;;
    *) die "the registry was not asked as expected: $seen" ;;
esac
# The login is shown without its password, which is nowhere to be read.
inside "$PRIVATE" m registry list || die "\`merkeb registry list\` failed"
printf '%s\n' "$said" | grep -Eq '^ +localhost:18500 +st-puller +[0-9]{4}-' || die "the login is not listed"
case "$said" in *"$registry_pass"*) die "\`merkeb registry list\` shows the password" ;; esac
inside "$PRIVATE" m logs -n 200 || die "the logs of the app with a private image cannot be read"
case "$said" in *"$registry_pass"*) die "the password of the registry is in the app's log" ;; esac
[ -z "$(remote 'ls /run/merkeb/containers/logins 2>/dev/null')" ] \
    || die "the logins of a build were left on the server: $(remote 'ls -la /run/merkeb/containers/logins')"
[ "$(remote 'stat -c %a /run/merkeb/containers/logins')" = "700" ] \
    || die "the directory of the logins is open to others"
private_id="$(sed -n 's/^id = "\(.*\)"$/\1/p' "$PRIVATE/merkeb.toml")"
[ -n "$private_id" ] || die "merkeb.toml of the app with a private image has no id"
remote "[ -d /var/lib/merkeb/agent/apps/$private_id ]" || die "the app with a private image is not where apps are kept"
if remote "grep -rIlF -- '$registry_pass' /var/lib/merkeb/agent/apps/$private_id"; then
    die "the password of the registry is written among the files of the app"
fi
# What the agent remembers for a restart is without it.
remote "[ -s /var/lib/merkeb/agent/last-spec.json ]" || die "the agent remembers nothing of what it was asked"
if remote "grep -q -e st-puller -e '\"registries\"' /var/lib/merkeb/agent/last-spec.json"; then
    die "the agent keeps the login at the registry on its disk"
fi
# Logged out, the next build is refused again.
inside "$PRIVATE" m registry logout localhost:18500 || die "\`merkeb registry logout\` failed"
inside "$PRIVATE" m registry list || die "\`merkeb registry list\` failed"
expect "logged in at no registry"
if inside "$PRIVATE" m registry logout localhost:18500; then die "logged out twice"; fi
expect "not logged in at 'localhost:18500'"
box_podman "rmi -f localhost:18500/st/base:latest" >/dev/null
echo "# changed" >> "$PRIVATE/Dockerfile"
sed -i.bak 's/^FROM localhost:18500\/st\/base:latest AS private$/FROM localhost:18500\/st\/base:again AS private/' "$PRIVATE/Dockerfile" \
    && rm -f "$PRIVATE/Dockerfile.bak"
if inside "$PRIVATE" m deploy; then die "a private image was fetched after logging out"; fi
expect 'log the app in with `merkeb registry login localhost:18500`'
# What ran goes on running.
[ "$(answer 18093 /)" = "kept-in-a-private-image" ] || die "a build that was refused took the app down"
inside "$PRIVATE" m delete --yes || die "could not delete the app with a private image"
inside "$REGISTRY" m delete --yes || die "could not delete the registry of the test"
remote "mv -f /etc/merkeb/registries.conf.st /etc/merkeb/registries.conf"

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
# The same runner on a pull request: the project is deployed a second
# time, as a preview beside the app, and deleted when it is closed.
inside "$PROJECT/api" m github --previews || die "\`merkeb github --previews\` failed"
expect "Wrote .github/workflows/merkeb-preview.yml"
token="$(printf '%s\n' "$said" | grep -o 'merkeb_token_[A-Za-z0-9_-]*' | head -n 1)"
[ -n "$token" ] || die "the access token was not shown again"
preview_workflow="$PROJECT/.github/workflows/merkeb-preview.yml"
grep -q 'merkeb deploy --preview "$PREVIEW"' "$preview_workflow" || die "the preview workflow deploys no preview"
grep -q 'merkeb preview delete "$PREVIEW" --yes' "$preview_workflow" || die "the preview workflow deletes no preview"
runner_dir="$runner/checkout/api"
on_runner() {
    local status=0
    said="$(cd "$runner_dir" && MERKEB_HOME="$runner/home" MERKEB_SERVER="$server" \
        MERKEB_TOKEN="$token" MERKEB_CA_CERT="$runner/server.pem" \
        MERKEB_PREVIEW_SUMMARY="$runner/preview.md" "$MERKEB" "$@" 2>&1 </dev/null)" || status=$?
    printf '%s\n' "$said" | sed 's/^/    /'
    return "$status"
}
# The port of a preview, as `merkeb preview list` in a directory has it.
preview_port() {
    inside "${2:-$PROJECT/api}" m preview list >/dev/null || die "\`merkeb preview list\` failed"
    printf '%s\n' "$said" | sed -n "s/.*${1:-stshop-api-pr-5} .*port \\([0-9][0-9]*\\).*/\\1/p" | head -n 1
}
sed -i.bak 's/version=3/version=4/' "$runner/checkout/api/server.py" && rm -f "$runner/checkout/api/server.py.bak"
on_runner deploy --preview pr-5 || die "the preview of the pull request did not deploy"
expect "Created the preview 'stshop-api-pr-5'"
expect "Database 'stshop_api_pr_5' is ready"
expect "Preview 'pr-5':"
cmp -s "$runner/checkout/api/merkeb.toml" "$PROJECT/api/merkeb.toml" || die "deploying a preview changed merkeb.toml"
grep -q '^\*\*Preview `pr-5`\*\*' "$runner/preview.md" || die "nothing was written to put under the pull request: $(cat "$runner/preview.md" 2>&1)"
grep -q 'stshop-api-pr-5' "$runner/preview.md" || die "what goes under the pull request does not name the preview"
previewed="$(preview_port)"
[ -n "$previewed" ] && [ "$previewed" != "18081" ] || die "the preview has no port of its own: '$previewed'"
# The change, the app's secret, and a database of its own that its
# release command filled. The app is as it was.
[ "$(answer "$previewed" /)" = "version=4 notes=1 greeting=hello" ] \
    || die "the preview answers: $(answer "$previewed" /)"
[ "$(answer 18081 /)" = "version=3 notes=3 greeting=hello" ] \
    || die "with a preview beside it the API answers: $(answer 18081 /)"
# A second push to the pull request is a release of the same preview.
sed -i.bak 's/version=4/version=5/' "$runner/checkout/api/server.py" && rm -f "$runner/checkout/api/server.py.bak"
on_runner deploy --preview pr-5 || die "the second deploy of the preview failed"
case "$said" in *"Created the preview"*) die "the second push made a second preview" ;; esac
previewed="$(preview_port)"
[ "$(answer "$previewed" /)" = "version=5 notes=2 greeting=hello" ] \
    || die "after the second push the preview answers: $(answer "$previewed" /)"
# The pull request is closed: the preview goes, with its database.
on_runner preview delete pr-5 --yes || die "the preview could not be deleted"
expect "The preview 'pr-5' is deleted (stshop-api-pr-5)"
gone=no
for _ in $(seq 1 60); do
    if [ -z "$(answer "$previewed" /)" ] \
        && [ "$(remote "runuser -u postgres -- psql -X -q -tA -c \"SELECT count(*) FROM pg_database WHERE datname = 'stshop_api_pr_5'\"" || true)" = "0" ]; then
        gone=yes
        break
    fi
    sleep 1
done
[ "$gone" = "yes" ] || die "the deleted preview left its app or its database behind"
# It is listed as being deleted until the server hears that it is gone.
for _ in $(seq 1 60); do
    m db list >/dev/null || die "could not list databases"
    case "$said" in *stshop_api_pr_5*) sleep 1 ;; *) break ;; esac
done
case "$said" in *stshop_api_pr_5*) die "the database of the deleted preview is still listed" ;; esac
expect "stshop_api"
on_runner preview delete pr-5 --yes || die "deleting a preview that is gone failed"
expect "nothing to delete"
# The whole project as a preview, from its root: one of every service,
# and the one that does not build is said to have failed.
runner_dir="$runner/checkout"
if on_runner deploy --preview pr-6; then die "a preview with a service that does not build counted as deployed"; fi
expect "Created the preview 'stshop-api-pr-6'"
expect "Created the preview 'stshop-web-pr-6'"
expect "1 of 3 services did not deploy"
expect "Preview 'pr-6':"
for name in stshop-api-pr-6 stshop-web-pr-6 stshop-broken-pr-6; do
    grep -q "$name" "$runner/preview.md" || die "what goes under the pull request does not name $name"
done
[ "$(answer "$(preview_port stshop-api-pr-6 "$PROJECT")" /)" = "version=5 notes=1 greeting=hello" ] \
    || die "the preview of the API in the project answers: $(answer "$(preview_port stshop-api-pr-6 "$PROJECT")" /)"
web_preview="$(preview_port stshop-web-pr-6 "$PROJECT")"
[ -n "$web_preview" ] && [ "$web_preview" != "18082" ] || die "the preview of the site has no port of its own: '$web_preview'"
case "$(answer "$web_preview" /)" in
    *"<h1>stshop</h1>"*) ;;
    *) die "the preview of the site answers: $(answer "$web_preview" /)" ;;
esac
[ "$(status_of 18082 /)" = "200" ] || die "the site itself stopped answering beside its preview"
on_runner preview delete pr-6 --yes || die "the preview of the project could not be deleted"
for name in stshop-api-pr-6 stshop-web-pr-6 stshop-broken-pr-6; do
    expect "$name"
done
for _ in $(seq 1 60); do
    [ -n "$(answer "$web_preview" /)" ] || break
    sleep 1
done
[ -z "$(answer "$web_preview" /)" ] || die "the deleted preview of the site still answers"
m apps || die "could not list apps"
case "$said" in *pr-6*) die "an app of the deleted preview is still listed" ;; esac
runner_dir="$runner/checkout/api"
[ "$(answer 18081 /)" = "version=3 notes=3 greeting=hello" ] \
    || die "after its preview was deleted the API answers: $(answer 18081 /)"
inside "$PROJECT/api" m github --remove || die "\`merkeb github --remove\` failed"
expect "Removed the access token"
expect "Removed .github/workflows/merkeb-preview.yml"
[ ! -e "$workflow" ] && [ ! -e "$preview_workflow" ] || die "a workflow is still there"
if pushed; then die "the token still deploys after it was removed"; fi

# The same from GitLab and from Bitbucket. What their pipelines would run
# is read out of the files that were written, and run as written, but for
# the two commands that install merkeb. Of a file with several jobs, the
# one that is named.
piped() {
    awk -v q="'" -v job="${2:-}" '
        job != "" && $0 == job ":" { mine = 1; next }
        job != "" && mine && /^[^ #]/ { exit }
        job != "" && !mine { next }
        /^ *script:$/ { on = 1; next }
        !on { next }
        /merkeb:end/ { exit }
        block && length($0) >= n && substr($0, 1, n) ~ /^ +$/ { print substr($0, n + 1); next }
        { block = 0 }
        /^ *- \|$/ { n = index($0, "-") + 1; block = 1; next }
        $0 ~ "^ *- " q ".*" q "$" {
            s = $0
            sub("^ *- " q, "", s)
            sub(q "$", "", s)
            gsub(q q, q, s)
            print s
        }
    ' "$1"
}
pipeline() {
    local status=0
    piped "$1" "${2:-}" > "$runner/pipeline.sh"
    sed -n '1p' "$runner/pipeline.sh" | grep -q '^apt-get update' || die "the pipeline does not begin by getting curl: $(sed -n '1p' "$runner/pipeline.sh")"
    sed -n '2p' "$runner/pipeline.sh" | grep -q 'install.sh | MERKEB_INSTALL_DIR=/usr/local/bin sh$' || die "the pipeline does not install merkeb: $(sed -n '2p' "$runner/pipeline.sh")"
    sed -i.bak '1,2d' "$runner/pipeline.sh" && rm -f "$runner/pipeline.sh.bak"
    said="$(cd "$runner/checkout" && MERKEB_HOME="$runner/home" MERKEB_TOKEN="$token" \
        PATH="$(cd "$(dirname "$(command -v "$MERKEB")")" && pwd):$PATH" sh -eu "$runner/pipeline.sh" 2>&1 </dev/null)" || status=$?
    printf '%s\n' "$said" | sed 's/^/    /'
    return "$status"
}
git -C "$PROJECT" remote set-url origin https://gitlab.com/st-nobody/team/stshop.git
if inside "$PROJECT/api" m github; then die "\`merkeb github\` took a GitLab repository"; fi
expect "there is \`merkeb gitlab\`"
printf 'check:\n  script:\n    - "true"\n' > "$PROJECT/.gitlab-ci.yml"
inside "$PROJECT/api" m gitlab || die "\`merkeb gitlab\` failed"
expect "Wrote .gitlab/merkeb.yml"
expect "Added it to what .gitlab-ci.yml includes"
expect "https://gitlab.com/st-nobody/team/stshop/-/settings/ci_cd"
token="$(printf '%s\n' "$said" | grep -o 'merkeb_token_[A-Za-z0-9_-]*' | head -n 1)"
[ -n "$token" ] || die "the access token for GitLab was not shown"
grep -q "local: '.gitlab/merkeb.yml'" "$PROJECT/.gitlab-ci.yml" || die ".gitlab-ci.yml does not include the job"
grep -q '^check:$' "$PROJECT/.gitlab-ci.yml" || die ".gitlab-ci.yml lost what it held"
sed -i.bak 's/version=5/version=6/' "$runner/checkout/api/server.py" && rm -f "$runner/checkout/api/server.py.bak"
cp "$PROJECT/.gitlab/merkeb.yml" "$runner/gitlab.yml"
pipeline "$runner/gitlab.yml" merkeb-deploy || die "what GitLab's pipeline runs did not deploy"
[ "$(answer 18081 /)" = "version=6 notes=4 greeting=hello" ] \
    || die "after GitLab's pipeline the API answers: $(answer 18081 /)"
if grep -q '^merkeb-preview' "$PROJECT/.gitlab/merkeb.yml"; then die "jobs for merge requests were written without being asked for"; fi
# A merge request: the job for it deploys a preview of its own, and the one
# GitLab runs when it is merged or closed deletes it.
inside "$PROJECT/api" m gitlab --previews || die "\`merkeb gitlab --previews\` failed"
expect "Wrote .gitlab/merkeb.yml"
expect "every merge request from a branch of this project is deployed as a preview of its own"
expect "not protected, since merge requests are not"
token="$(printf '%s\n' "$said" | grep -o 'merkeb_token_[A-Za-z0-9_-]*' | head -n 1)"
[ -n "$token" ] || die "the access token for GitLab was not shown again"
for job in merkeb-deploy merkeb-preview merkeb-preview-stop; do
    grep -q "^$job:\$" "$PROJECT/.gitlab/merkeb.yml" || die "the job $job was not written"
done
cp "$PROJECT/.gitlab/merkeb.yml" "$runner/gitlab.yml"
sed -i.bak 's/version=6/version=7/' "$runner/checkout/api/server.py" && rm -f "$runner/checkout/api/server.py.bak"
merge_request() {
    CI_MERGE_REQUEST_IID=7 CI_PROJECT_DIR="$runner/checkout" \
        CI_MERGE_REQUEST_PROJECT_URL=https://gitlab.com/st-nobody/team/stshop pipeline "$runner/gitlab.yml" "$1"
}
merge_request merkeb-preview || die "what GitLab runs for a merge request did not deploy a preview"
expect "Created the preview 'stshop-api-mr-7'"
expect "Preview 'mr-7':"
# The address GitLab shows on the merge request: the preview's own, or
# the merge request where it has none.
grep -Eq '^MERKEB_PREVIEW_URL=https?://[^ ]+$' "$runner/checkout/merkeb-preview.env" \
    || die "GitLab was not told where the preview is: $(cat "$runner/checkout/merkeb-preview.env" 2>&1)"
[ "$(wc -l < "$runner/checkout/merkeb-preview.env")" = "1" ] || die "GitLab was told more than an address"
previewed="$(preview_port stshop-api-mr-7)"
[ -n "$previewed" ] && [ "$previewed" != "18081" ] || die "the preview of the merge request has no port of its own: '$previewed'"
[ "$(answer "$previewed" /)" = "version=7 notes=1 greeting=hello" ] \
    || die "the preview of the merge request answers: $(answer "$previewed" /)"
[ "$(answer 18081 /)" = "version=6 notes=4 greeting=hello" ] \
    || die "with the preview of a merge request beside it the API answers: $(answer 18081 /)"
# A second push to the merge request is a release of the same preview.
sed -i.bak 's/version=7/version=8/' "$runner/checkout/api/server.py" && rm -f "$runner/checkout/api/server.py.bak"
merge_request merkeb-preview || die "the second pipeline of the merge request failed"
case "$said" in *"Created the preview"*) die "the second push made a second preview" ;; esac
[ "$(answer "$(preview_port stshop-api-mr-7)" /)" = "version=8 notes=2 greeting=hello" ] \
    || die "after the second push the preview of the merge request answers: $(answer "$(preview_port stshop-api-mr-7)" /)"
# Written anew without saying so, the jobs for merge requests stay.
inside "$PROJECT/api" m gitlab || die "\`merkeb gitlab\` failed the second time"
token="$(printf '%s\n' "$said" | grep -o 'merkeb_token_[A-Za-z0-9_-]*' | head -n 1)"
[ -n "$token" ] || die "the access token for GitLab was not shown the third time"
cmp -s "$PROJECT/.gitlab/merkeb.yml" "$runner/gitlab.yml" || die "writing the job again changed it"
# The merge request is merged or closed.
previewed="$(preview_port stshop-api-mr-7)"
merge_request merkeb-preview-stop || die "what GitLab runs when a merge request is closed failed"
expect "The preview 'mr-7' is deleted (stshop-api-mr-7)"
for _ in $(seq 1 60); do
    [ -n "$(answer "$previewed" /)" ] || break
    sleep 1
done
[ -z "$(answer "$previewed" /)" ] || die "the preview of the closed merge request still answers"
for _ in $(seq 1 60); do
    m db list >/dev/null || die "could not list databases"
    case "$said" in *stshop_api_mr_7*) sleep 1 ;; *) break ;; esac
done
case "$said" in *stshop_api_mr_7*) die "the database of the closed merge request's preview is still listed" ;; esac
merge_request merkeb-preview-stop || die "closing a merge request whose preview is gone failed"
expect "nothing to delete"
rm -f "$runner/checkout/merkeb-preview.env"
# The branch of the merge request is left: the checkout is the main one again.
sed -i.bak 's/version=8/version=6/' "$runner/checkout/api/server.py" && rm -f "$runner/checkout/api/server.py.bak"
[ "$(answer 18081 /)" = "version=6 notes=4 greeting=hello" ] \
    || die "after the preview of the merge request the API answers: $(answer 18081 /)"
inside "$PROJECT/api" m gitlab --remove || die "\`merkeb gitlab --remove\` failed"
expect "Removed the access token"
[ ! -e "$PROJECT/.gitlab/merkeb.yml" ] && [ ! -d "$PROJECT/.gitlab" ] || die "the job for GitLab is still there"
[ "$(cat "$PROJECT/.gitlab-ci.yml")" = "$(printf 'check:\n  script:\n    - "true"\n')" ] \
    || die ".gitlab-ci.yml is not what it was: $(cat "$PROJECT/.gitlab-ci.yml")"
if pipeline "$runner/gitlab.yml" merkeb-deploy; then die "GitLab's token still deploys after it was removed"; fi
rm -f "$PROJECT/.gitlab-ci.yml"

git -C "$PROJECT" remote set-url origin git@bitbucket.org:st-nobody/stshop.git
printf 'pipelines:\n  branches:\n    main:\n      - step:\n          script:\n            - make\n' > "$PROJECT/bitbucket-pipelines.yml"
inside "$PROJECT/api" m bitbucket --branch main || die "\`merkeb bitbucket\` failed"
expect "Added the deploy to what bitbucket-pipelines.yml runs on a push to 'main'"
expect "Repository variables"
token="$(printf '%s\n' "$said" | grep -o 'merkeb_token_[A-Za-z0-9_-]*' | head -n 1)"
[ -n "$token" ] || die "the access token for Bitbucket was not shown"
sed -i.bak 's/version=6/version=7/' "$runner/checkout/api/server.py" && rm -f "$runner/checkout/api/server.py.bak"
# Only the step that was added: the one before it is the repository's own.
sed -n '/merkeb:begin/,$p' "$PROJECT/bitbucket-pipelines.yml" > "$runner/step.yml"
pipeline "$runner/step.yml" || die "what Bitbucket's pipeline runs did not deploy"
[ "$(answer 18081 /)" = "version=7 notes=5 greeting=hello" ] \
    || die "after Bitbucket's pipeline the API answers: $(answer 18081 /)"
inside "$PROJECT/api" m bitbucket --remove || die "\`merkeb bitbucket --remove\` failed"
expect "Took the deploy out of bitbucket-pipelines.yml"
expect "Removed the access token"
[ "$(cat "$PROJECT/bitbucket-pipelines.yml")" = "$(printf 'pipelines:\n  branches:\n    main:\n      - step:\n          script:\n            - make\n')" ] \
    || die "bitbucket-pipelines.yml is not what it was: $(cat "$PROJECT/bitbucket-pipelines.yml")"
if pipeline "$runner/step.yml"; then die "Bitbucket's token still deploys after it was removed"; fi
rm -f "$PROJECT/bitbucket-pipelines.yml"
git -C "$PROJECT" remote set-url origin https://github.com/st-nobody/stshop.git

# ── Teams ──────────────────────────────────────────────────────────────────
step "A team works on an app and its database, each member as far as their role goes"
MERKEB_NEW_PASSWORD="$MERKEB_PASSWORD" m user add -u st-mate || die "could not add a second account"
MERKEB_HOME="$WORK/mate-home" m login -u st-mate --server "$server" --ca-cert "$runner/server.pem" \
    || die "the second account could not log in"
# A command of the second account, in the API's directory.
mate() { MERKEB_HOME="$WORK/mate-home" inside "$PROJECT/api" m "$@"; }
if mate status; then die "an account with no part in the app sees it"; fi
expect "App not found"
m team create st-team || die "could not make a team"
m team add st-team st-mate --role viewer || die "could not add a member to the team"
expect "'st-mate' is a viewer of the team 'st-team'"
if mate status; then die "a member sees an app that was not put into the team"; fi
inside "$PROJECT/api" m team share st-team || die "could not put the app into the team"
expect "stshop-api is in the team 'st-team'"

# A viewer sees the app and its database, and changes neither.
mate status || die "a viewer cannot see the app of the team"
expect "st-team (you are a viewer; it is st-admin's)"
mate logs -n 5 || die "a viewer cannot read the logs of the app"
MERKEB_HOME="$WORK/mate-home" m db list || die "a viewer cannot list the databases of the team"
expect "stshop_api"
case "$said" in *st_both*) die "a member of the team sees a database that is not the team's" ;; esac
mate db backups || die "a viewer cannot list the backups of the database"
for refused in "restart" "deploy --force" "secret set ST_MATE=1" "db url" "db backup" \
    "db backup --download $WORK/mate.dump" "db delete stshop_api --yes" "delete --yes"; do
    # shellcheck disable=SC2086
    if mate $refused; then die "a viewer could run: $refused"; fi
    case "$said" in
        *"but not change it"* | *"is not yours to delete or to hand on"*) ;;
        *) die "a viewer was refused '$refused' for another reason" ;;
    esac
done
[ ! -e "$WORK/mate.dump" ] || die "a viewer was given the data of the database"

# A developer deploys and backs up, and deletes nothing.
m team add st-team st-mate || die "could not make the member a developer"
expect "'st-mate' is a developer of the team 'st-team'"
mate db backup || die "a developer could not back the database up"
mate db url || die "a developer could not read the address of the database"
mate deploy --force || die "a developer could not deploy the app of the team"
[ "$(answer 18081 /)" = "version=2 notes=6 greeting=hello" ] \
    || die "after the deploy of a developer the API answers: $(answer 18081 /)"
for refused in "db delete stshop_api --yes" "delete --yes" "team unshare"; do
    # shellcheck disable=SC2086
    if mate $refused; then die "a developer could run: $refused"; fi
    case "$said" in
        *"is not yours to delete or to hand on"*) ;;
        *) die "a developer was refused '$refused' for another reason" ;;
    esac
done
m team show st-team || die "could not show the team"
expect "stshop-api"
expect "Databases: stshop_api"

# Out of the team, the app and its database are their owner's alone.
inside "$PROJECT/api" m team unshare || die "could not take the app out of the team"
if mate status; then die "the app is still seen after it left the team"; fi
MERKEB_HOME="$WORK/mate-home" m db list || die "the second account cannot list its databases"
case "$said" in *stshop_api*) die "the database is still seen after its app left the team" ;; esac
m team delete st-team || die "could not delete the team"
m user remove st-mate --yes || die "could not remove the second account"
[ "$(answer 18081 /)" = "version=2 notes=6 greeting=hello" ] \
    || die "after the team was deleted the API answers: $(answer 18081 /)"

# ── An app on two servers ──────────────────────────────────────────────────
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

if [ -n "${SECOND:-}" ]; then
    step "A second server is added, and an app runs on both: the first shares its requests out"
    second_ssh=(-o BatchMode=yes -o ConnectTimeout=30 -o ConnectionAttempts=3)
    second_connection=()
    [ -z "${SECOND_SSH_PORT:-}" ] || { second_ssh+=(-p "$SECOND_SSH_PORT"); second_connection+=(--ssh-port "$SECOND_SSH_PORT"); }
    [ -z "${SECOND_IDENTITY:-}" ] || { second_ssh+=(-i "$SECOND_IDENTITY"); second_connection+=(--identity "$SECOND_IDENTITY"); }
    second_url=()
    [ -z "${SECOND_URL:-}" ] || second_url=(--server-url "$SECOND_URL")
    # Run a command on the second machine as root.
    remote2() {
        local sudo="sudo -n "
        [ "${SECOND%%@*}" != "root" ] || sudo=""
        # shellcheck disable=SC2029  # expanded here on purpose
        ssh "${second_ssh[@]}" "$SECOND" "${sudo}bash -c $(printf '%q' "$1")"
    }
    m server add st-second "$SECOND" "${second_connection[@]}" "${from[@]}" "${second_url[@]}" \
        || die "the second server could not be added"
    m server list || die "could not list the servers"
    expect "st-second"
    [ "$(remote 'uname -n')" != "$(remote2 'uname -n')" ] \
        || die "the second server is the first one: the test needs two machines"

    SPREAD="$WORK/spread"
    mkdir -p "$SPREAD"
    cat > "$SPREAD/server.py" <<'EOF'
import http.server, os, socket

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = "version=1 machine=%s asked=%s for=%s" % (
            socket.gethostname(), self.headers.get("Host", ""),
            self.headers.get("X-Forwarded-For", "").replace(" ", ""))
        self.send_response(200)
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *args):
        pass

print("spread is up on " + socket.gethostname(), flush=True)
http.server.ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), Handler).serve_forever()
EOF
    cat > "$SPREAD/merkeb.toml" <<'EOF'
name = "st-spread"
runtime = "system"
command = "python3 server.py"
also_on = ["st-second"]
EOF
    # With two servers, a new app has to say which is its first.
    if inside "$SPREAD" m deploy; then die "an app was created without saying on which of two servers"; fi
    expect "Several servers exist (main, st-second)"
    inside "$SPREAD" m deploy --server main || die "the app could not be deployed on two servers"
    expect "st-spread now also runs on st-second"
    expect "Running on 'st-second'"
    inside "$SPREAD" m domain add st-spread.localhost || die "could not give the app an address"
    # Twelve requests at the app's address on the first server, one
    # answer a line.
    asked_twelve() {
        remote 'for _ in 1 2 3 4 5 6 7 8 9 10 11 12; do curl -sk --max-time 10 --resolve st-spread.localhost:443:127.0.0.1 https://st-spread.localhost/ || true; echo; done' || true
    }
    # How many machines answered, and what else the answers say.
    machines() { printf '%s\n' "$1" | tr ' ' '\n' | sed -n 's/^machine=//p' | sort -u | grep -c . || true; }
    versions() { printf '%s\n' "$1" | tr ' ' '\n' | sed -n 's/^version=//p' | sort -u | tr '\n' ' '; }
    answered() { printf '%s\n' "$1" | grep -c '^version=' || true; }
    # Wait until this many machines answer, every request answered.
    shared_out() {
        local got=""
        for _ in $(seq 1 45); do
            got="$(asked_twelve)"
            if [ "$(answered "$got")" = 12 ] && [ "$(machines "$got")" = "$1" ]; then
                printf '%s\n' "$got"
                return 0
            fi
            sleep 2
        done
        printf '%s\n' "$got"
        return 1
    }
    got="$(shared_out 2)" || die "the requests are not shared out between the two servers: $got"
    # Each instance is asked under the app's own address, and told who
    # asked first, whichever server it is on.
    [ "$(printf '%s\n' "$got" | grep -c ' asked=st-spread.localhost for=127.0.0.1,')" = 12 ] \
        || die "an instance was not told the address or who asked: $got"

    # The second server answers nobody but the first: not one who shows
    # no certificate, on either machine.
    spread_id="$(sed -n 's/^id = "\(.*\)"/\1/p' "$SPREAD/merkeb.toml" | tr -d '-')"
    [ -n "$spread_id" ] || die "the app has no id in merkeb.toml"
    inner="$spread_id.merkeb.internal"
    for on in remote remote2; do
        code="$($on "curl -sk -o /dev/null --max-time 10 -w '%{http_code}' --resolve $inner:443:127.0.0.1 https://$inner/ || true")"
        [ "$code" != 200 ] || die "the app answers between servers to one who proves nothing"
        owner="$($on "stat -c '%U %a' /etc/merkeb/caddy/mesh/key.pem")"
        [ "$owner" = "caddy 600" ] || die "the key servers prove themselves with is open to others: $owner"
    done
    remote2 "grep -q '$inner {' /etc/merkeb/caddy/apps.caddy" \
        || die "the second server has no site for the first to ask"

    # The second server's proxy goes away: every request is still
    # answered, by the first. It comes back and is used again.
    remote2 'systemctl stop caddy' || die "could not stop the proxy of the second server"
    got="$(asked_twelve)"
    [ "$(answered "$got")" = 12 ] || die "requests were lost while the second server was away: $got"
    [ "$(machines "$got")" = 1 ] || die "a server that is away answered: $got"
    remote2 'systemctl start caddy' || die "could not start the proxy of the second server"
    got="$(shared_out 2)" || die "the second server is not used again after it came back: $got"

    # A new release goes to the first server, and from there to the other.
    sed -i.bak 's/version=1/version=2/' "$SPREAD/server.py" && rm -f "$SPREAD/server.py.bak"
    inside "$SPREAD" m deploy || die "the second release could not be deployed on two servers"
    expect "Running on 'st-second'"
    got="$(shared_out 2)" || die "after the second release the two servers do not both answer: $got"
    [ "$(versions "$got")" = "2 " ] || die "a server still answers with the release before: $got"

    # One that does not start on the first never reaches the second.
    sed -i.bak 's/^command = .*/command = "python3 missing.py"/' "$SPREAD/merkeb.toml" && rm -f "$SPREAD/merkeb.toml.bak"
    if inside "$SPREAD" m deploy; then die "a release that cannot start was deployed"; fi
    got="$(shared_out 2)" || die "a failed release took a server away: $got"
    [ "$(versions "$got")" = "2 " ] || die "a failed release answers: $got"
    inside "$SPREAD" m status || die "could not read the status of the app"
    printf '%s\n' "$said" | grep 'On st-second' | grep -q RUNNING \
        || die "the second server is not shown running the app"
    sed -i.bak 's/^command = .*/command = "python3 server.py"/' "$SPREAD/merkeb.toml" && rm -f "$SPREAD/merkeb.toml.bak"
    inside "$SPREAD" m deploy || die "the app could not be deployed again after a failed release"
    got="$(shared_out 2)" || die "after a good release the two servers do not both answer: $got"

    # Stopped, it stops on both; started, it runs on both.
    inside "$SPREAD" m stop || die "could not stop the app"
    stopped=no
    for _ in $(seq 1 30); do
        if ! remote2 "grep -q '$inner {' /etc/merkeb/caddy/apps.caddy" \
            && inside "$SPREAD" m status >/dev/null \
            && printf '%s\n' "$said" | grep 'On st-second' | grep -q STOPPED; then
            stopped=yes
            break
        fi
        sleep 2
    done
    [ "$stopped" = yes ] || die "the app did not stop on the second server"
    inside "$SPREAD" m start || die "could not start the app"
    got="$(shared_out 2)" || die "after a start the two servers do not both answer: $got"

    # On the second server it is a unit of its own, as on the first.
    remote2 "systemctl list-units --all --no-legend 'merkeb-app-$spread_id-*' | grep -q ." \
        || die "the app has no unit of its own on the second server"

    # What it prints says which server printed it.
    inside "$SPREAD" m logs -n 300 || die "could not read the logs of the app"
    expect "[st-second] spread is up on $(remote2 'uname -n')"
    expect "[main] spread is up on $(remote 'uname -n')"

    # An app on two servers uses its databases from both: they stay on
    # the first server, and the second reaches them through ports of its
    # own, over the port the two already ask each other on.
    cat > "$SPREAD/server.py" <<'PY'
import http.server, os, socket, struct, threading, urllib.parse

lock = threading.Lock()
redis = None
connects = 0

def talk(conn, *words):
    conn.sendall(("*%d\r\n" % len(words) + "".join("$%d\r\n%s\r\n" % (len(w), w) for w in words)).encode())
    line = b""
    while not line.endswith(b"\r\n"):
        part = conn.recv(1)
        if not part:
            raise OSError("closed")
        line += part
    return line.decode().strip()

def count():
    """Count one up in Redis, over one connection kept for as long as it lasts."""
    global redis, connects
    with lock:
        for attempt in (1, 2):
            try:
                if redis is None:
                    redis = socket.create_connection(
                        (os.environ["REDIS_HOST"], int(os.environ["REDIS_PORT"])), timeout=10)
                    connects += 1
                    talk(redis, "AUTH", os.environ["REDIS_PASSWORD"])
                return talk(redis, "INCR", "hits").lstrip(":")
            except OSError:
                redis = None
                if attempt == 2:
                    raise

def postgres():
    """What PostgreSQL says when asked whether it speaks TLS: S or N."""
    url = urllib.parse.urlparse(os.environ["DATABASE_URL"])
    conn = socket.create_connection((url.hostname, url.port), timeout=10)
    conn.sendall(struct.pack("!II", 8, 80877103))
    answer = conn.recv(1).decode()
    conn.close()
    return "%s@%d" % (answer, url.port)

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/count":
            try:
                body = "count=%s machine=%s connects=%d redis=%s postgres=%s" % (
                    count(), socket.gethostname(), connects, os.environ["REDIS_PORT"], postgres())
            except Exception as e:
                body = "failed machine=%s %r" % (socket.gethostname(), e)
        else:
            body = "version=3 machine=%s asked=%s for=%s" % (
                socket.gethostname(), self.headers.get("Host", ""),
                self.headers.get("X-Forwarded-For", "").replace(" ", ""))
        self.send_response(200)
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *args):
        pass

print("spread is up on " + socket.gethostname(), flush=True)
http.server.ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), Handler).serve_forever()
PY
    printf 'database = ["postgres", "redis"]\n' >> "$SPREAD/merkeb.toml"
    inside "$SPREAD" m deploy || die "an app on two servers could not be given databases"
    expect "Running on 'st-second'"
    got="$(shared_out 2)" || die "with databases the two servers do not both answer: $got"
    [ "$(versions "$got")" = "3 " ] || die "a server still answers with the release before the databases: $got"

    first_name="$(remote 'uname -n')"
    second_name="$(remote2 'uname -n')"
    counted_twelve() {
        remote 'for _ in 1 2 3 4 5 6 7 8 9 10 11 12; do curl -sk --max-time 30 --resolve st-spread.localhost:443:127.0.0.1 https://st-spread.localhost/count || true; echo; done' || true
    }
    # Twelve counts in a row, from both machines, none lost and none twice.
    counted() {
        local got="" numbers=""
        for _ in $(seq 1 30); do
            got="$(counted_twelve)"
            numbers="$(printf '%s\n' "$got" | sed -n 's/^count=\([0-9][0-9]*\) .*/\1/p' | sort -n | uniq)"
            if [ "$(printf '%s\n' "$numbers" | grep -c .)" = 12 ] \
                && [ "$(( $(printf '%s\n' "$numbers" | tail -n 1) - $(printf '%s\n' "$numbers" | head -n 1) ))" = 11 ] \
                && [ "$(machines "$got")" = 2 ]; then
                printf '%s\n' "$got"
                return 0
            fi
            sleep 2
        done
        printf '%s\n' "$got"
        return 1
    }
    # One word of the newest answer of a machine.
    said_by() { printf '%s\n' "$1" | grep " machine=$2 " | tail -n 1 | tr ' ' '\n' | sed -n "s/^$3=//p"; }
    got="$(counted)" || die "the two servers do not count in one database: $got"
    # On its own server the database is where it always was; on the other
    # it is behind a port kept for that.
    redis_here="$(said_by "$got" "$first_name" redis)"
    redis_there="$(said_by "$got" "$second_name" redis)"
    [ "$redis_here" = "$(set_of st_spread_redis port)" ] || die "the first server reaches Redis on port $redis_here"
    case "$redis_there" in
        20[0-9][0-9][0-9]) ;;
        *) die "the second server reaches Redis on port '$redis_there'" ;;
    esac
    [ "$redis_there" != "$redis_here" ] || die "the second server was given the first one's port"
    for name in "$first_name" "$second_name"; do
        case "$(said_by "$got" "$name" postgres)" in
            S@*|N@*) ;;
            *) die "PostgreSQL does not answer the app on $name: $got" ;;
        esac
    done
    case "$(said_by "$got" "$second_name" postgres)" in
        ?@20[0-9][0-9][0-9]) ;;
        *) die "the second server does not reach PostgreSQL through a port of its own: $got" ;;
    esac
    [ "$(said_by "$got" "$second_name" connects)" = 1 ] || die "the second server needed more than one connection to count: $got"

    # The door answers servers only: nobody who shows no certificate, and
    # nobody who does not know what the two were told.
    remote "grep -q 'https://door.merkeb.internal {' /etc/merkeb/caddy/apps.caddy" \
        || die "the first server has no door for the second to reach the database through"
    code="$(remote "curl -sk -o /dev/null --max-time 10 -w '%{http_code}' --resolve door.merkeb.internal:443:127.0.0.1 https://door.merkeb.internal/ || true")"
    [ "$code" = 000 ] || die "the door to the databases answers one who proves nothing: $code"
    # The second server has no database of the app, and no door.
    remote2 "! grep -q 'door.merkeb.internal' /etc/merkeb/caddy/apps.caddy" \
        || die "the second server opened a door though no database is there"
    redis_id="$(basename "$(dirname "$(conf_of st_spread_redis)")")"
    [ -n "$redis_id" ] || die "the Redis database of the app is not on the first server"
    code="$(remote2 "curl -s -o /dev/null --max-time 10 -w '%{http_code}' --cacert /etc/merkeb/caddy/mesh/ca.pem --cert /etc/merkeb/caddy/mesh/cert.pem --key /etc/merkeb/caddy/mesh/key.pem --http1.1 --connect-to door.merkeb.internal:443:$ADDRESS:443 -H 'Connection: Upgrade' -H 'Upgrade: merkeb-database' -H 'Authorization: Bearer guessed' https://door.merkeb.internal/$redis_id || true")"
    [ "$code" = 403 ] || die "a server that does not know the word for a database was answered $code"

    # The proxy of the first server takes a new configuration, as at
    # every deploy there. Not one count is lost; and a proxy that can
    # leaves the connection to the database open.
    inside "$SPREAD" m domain add st-spread-two.localhost || die "could not give the app a second address"
    sleep 5
    got="$(counted)" || die "after the proxy changed the two servers do not count in one database: $got"
    again="$(said_by "$got" "$second_name" connects)"
    caddy="$(remote 'caddy version' | sed 's/^v//' | cut -d' ' -f1)"
    minor="$(printf '%s' "$caddy" | cut -d. -f2)"
    # merkeb installs a Caddy that leaves such connections open.
    if [ "$(printf '%s' "$caddy" | cut -d. -f1)" -gt 2 ] || [ "${minor:-0}" -ge 7 ]; then
        [ "$again" = 1 ] || die "Caddy $caddy closed the connection to the database when its configuration changed: $got"
        remote "grep -q 'stream_close_delay' /etc/merkeb/caddy/apps.caddy" || die "Caddy $caddy was not told to leave connections open"
    else
        die "the first server was given Caddy $caddy, which ends open connections when its configuration changes"
    fi
    caddy="$(remote2 'caddy version' | sed 's/^v//' | cut -d' ' -f1)"
    minor="$(printf '%s' "$caddy" | cut -d. -f2)"
    [ "$(printf '%s' "$caddy" | cut -d. -f1)" -gt 2 ] || [ "${minor:-0}" -ge 7 ] \
        || die "the second server was given Caddy $caddy, which is from before 2.7"

    # The agent of the second server starts again, with nothing changed:
    # the way to the databases is there at once.
    remote2 'systemctl restart merkeb-agent' || die "could not restart the agent of the second server"
    got="$(counted)" || die "after its agent started again the second server does not reach the database: $got"

    # Back on one server: the other lets go of it.
    sed -i.bak '/^also_on = /d' "$SPREAD/merkeb.toml" && rm -f "$SPREAD/merkeb.toml.bak"
    inside "$SPREAD" m deploy || die "the app could not be taken off the second server"
    expect "st-spread no longer runs on st-second"
    gone=no
    for _ in $(seq 1 30); do
        if ! remote2 "grep -q '$inner {' /etc/merkeb/caddy/apps.caddy" \
            && ! remote2 "systemctl list-units --all --no-legend 'merkeb-app-$spread_id-*' | grep -q ." \
            && ! remote2 "python3 -c 'import socket; socket.create_connection((\"127.0.0.1\", $redis_there), 3)' 2>/dev/null" \
            && ! remote "grep -q 'door.merkeb.internal' /etc/merkeb/caddy/apps.caddy"; then
            gone=yes
            break
        fi
        sleep 2
    done
    [ "$gone" = yes ] || die "the second server still runs or answers for an app it was taken off, or still reaches its database"
    got="$(shared_out 1)" || die "the app does not answer from its one server: $got"

    inside "$SPREAD" m delete --yes || die "could not delete the app that was on two servers"
    m db delete st_spread --yes || die "could not delete the database of the app that was on two servers"
    m db delete st_spread_redis --yes || die "could not delete the Redis database of the app that was on two servers"
    step "Each server of an app answers for its domains, also while the first one is down"
    WIDE="$WORK/stwide"
    mkdir -p "$WIDE/web" "$WIDE/api" "$WIDE/side"
    cat > "$WIDE/merkeb.toml" <<'EOF'
name = "stwide"
services = ["api", "side", "web"]
EOF
    for service in web api side; do
        cat > "$WIDE/$service/server.py" <<'EOF'
import http.server, os, socket

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = "service=%s machine=%s asked=%s path=%s" % (
            os.environ["SERVICE"], socket.gethostname(), self.headers.get("Host", ""), self.path)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *args):
        pass

http.server.ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), Handler).serve_forever()
EOF
    done
    # The front is on both servers, and so is one of the two services
    # under its address; the other is on the first server alone.
    cat > "$WIDE/web/merkeb.toml" <<'EOF'
name = "stwide-web"
runtime = "system"
command = "python3 server.py"
also_on = ["st-second"]

[env]
SERVICE = "web"

[mounts]
"/api" = { service = "api", strip = true }
"/side" = "side"
EOF
    cat > "$WIDE/api/merkeb.toml" <<'EOF'
name = "stwide-api"
runtime = "system"
command = "python3 server.py"
also_on = ["st-second"]

[env]
SERVICE = "api"
EOF
    cat > "$WIDE/side/merkeb.toml" <<'EOF'
name = "stwide-side"
runtime = "system"
command = "python3 server.py"

[env]
SERVICE = "side"
EOF
    inside "$WIDE" m deploy --server main || die "the project on two servers could not be deployed"
    inside "$WIDE/web" m domain add st-wide.localhost || die "could not give the app on two servers a domain"
    expect "This app runs on 2 servers, and each of them answers for st-wide.localhost"
    printf '%s\n' "$said" | grep -q 'st-second  *[0-9a-f]' || die "the address of the second server is not shown with the domain"
    inside "$WIDE/web" m domain list || die "could not list the domains of the app on two servers"
    case "$said" in
        *"leads to none of the app's servers"* | *"has no DNS record that can be read from here"*) ;;
        *) die "it is not said where the domain of the app on two servers leads" ;;
    esac

    first_name="$(remote 'uname -n')"
    second_name="$(remote2 'uname -n')"
    # Twelve requests at the app's domain, made on one of its servers:
    # what each was answered, a line each.
    wide_asked() {
        "$1" "for _ in 1 2 3 4 5 6 7 8 9 10 11 12; do curl -sk --max-time 15 --resolve st-wide.localhost:443:127.0.0.1 https://st-wide.localhost$2 || true; echo; done" || true
    }
    # Wait until all twelve are answered by a service, from this many
    # machines: wide_out remote2 /path service 2
    wide_out() {
        local got=""
        for _ in $(seq 1 45); do
            got="$(wide_asked "$1" "$2")"
            if [ "$(printf '%s\n' "$got" | grep -c "^service=$3 ")" = 12 ] && [ "$(machines "$got")" = "$4" ]; then
                printf '%s\n' "$got"
                return 0
            fi
            sleep 2
        done
        printf '%s\n' "$got"
        return 1
    }
    # The second server answers for the domain as the first does, and
    # both share the requests out between the two.
    got="$(wide_out remote2 / web 2)" || die "asked at the second server, the domain is not answered by both servers: $got"
    [ "$(printf '%s\n' "$got" | grep -c ' asked=st-wide.localhost path=/$')" = 12 ] \
        || die "asked at the second server, the app was not told the address it was asked under: $got"
    got="$(wide_out remote / web 2)" || die "asked at the first server, the domain is not answered by both servers: $got"
    # A service under the app's address that runs on the second server
    # too is answered there, without its path.
    got="$(wide_out remote /api/x api 2)" || die "the first server does not share a mounted service out: $got"
    answered_there=no
    for _ in $(seq 1 30); do
        got="$(wide_out remote2 /api/x api 1)" || die "a mounted service that runs on the second server is not answered there: $got"
        if [ "$(printf '%s\n' "$got" | grep -c "machine=$second_name asked=st-wide.localhost path=/x\$")" = 12 ]; then
            answered_there=yes
            break
        fi
        sleep 2
    done
    [ "$answered_there" = yes ] || die "a mounted service on the second server was not asked there, or asked the wrong thing: $got"
    # One that runs on the first server alone is asked for there.
    got="$(wide_out remote2 /side/y side 1)" || die "a mounted service of the first server is not reached from the second: $got"
    [ "$(printf '%s\n' "$got" | grep -c "machine=$first_name asked=st-wide.localhost path=/side/y\$")" = 12 ] \
        || die "a mounted service of the first server was asked the wrong thing from the second: $got"
    got="$(wide_out remote /side/y side 1)" || die "a mounted service is not answered at the first server: $got"

    # The dashboard says the same of the servers.
    if [ "${DASHBOARD_TEST:-}" = "yes" ]; then
        open_dashboard "$MERKEB_HOME" 4792
        if ! DASHBOARD_URL="$dashboard_url" APP=stwide-web SERVERS="main st-second" node "$HERE/dashboard-servers-test.mjs"; then
            close_dashboard 4792
            die "the dashboard does not say that each server answers for the app's domains"
        fi
        close_dashboard 4792
    fi

    # With a certificate authority that checks a name at the address its
    # DNS gives: each server gets a certificate of its own, also for a
    # name that leads to the other server alone.
    wide_certified=no
    if [ "${ACME_TEST:-}" = "yes" ]; then
        step "Each server gets its own certificate, though the authority asks the other one"
        for tool in pebble pebble-challtestsrv openssl; do
            command -v "$tool" >/dev/null || die "ACME_TEST needs $tool on this computer"
        done
        ACME="$WORK/acme"
        mkdir -p "$ACME"
        # Where this computer reaches each machine, and each machine it.
        at1="$ADDRESS"
        at2="${SECOND#*@}"
        # shellcheck disable=SC2029
        here1="$(ssh "${ssh_options[@]}" "$TARGET" 'echo "${SSH_CLIENT%% *}"')"
        # shellcheck disable=SC2029
        here2="$(ssh "${second_ssh[@]}" "$SECOND" 'echo "${SSH_CLIENT%% *}"')"
        [ -n "$here1" ] && [ -n "$here2" ] || die "the machines do not say where they are reached from"
        openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2 \
            -keyout "$ACME/key.pem" -out "$ACME/cert.pem" -subj "/CN=merkeb test authority" \
            -addext "subjectAltName=IP:$here1,IP:$here2,IP:127.0.0.1" 2>/dev/null \
            || die "could not make a certificate for the test authority"
        cat > "$ACME/pebble.json" <<EOF
{
  "pebble": {
    "listenAddress": "0.0.0.0:14000",
    "managementListenAddress": "127.0.0.1:15000",
    "certificate": "$ACME/cert.pem",
    "privateKey": "$ACME/key.pem",
    "httpPort": 80,
    "tlsPort": 443,
    "ocspResponderURL": "",
    "externalAccountBindingRequired": false,
    "retryAfter": { "authz": 3, "order": 5 },
    "profiles": { "default": { "description": "for the test", "validityPeriod": 7776000 } }
  }
}
EOF
        pebble-challtestsrv -defaultIPv4 "" -defaultIPv6 "" -http01 "" -https01 "" -tlsalpn01 "" -doh "" \
            -dnsserver 127.0.0.1:8053 -management 127.0.0.1:8055 > "$ACME/dns.log" 2>&1 &
        dns_pid=$!
        PEBBLE_VA_NOSLEEP=1 PEBBLE_WFE_NONCEREJECT=0 pebble -config "$ACME/pebble.json" -dnsserver 127.0.0.1:8053 \
            > "$ACME/pebble.log" 2>&1 &
        acme_pid=$!
        trap 'kill "$acme_pid" "$dns_pid" 2>/dev/null || true' EXIT
        up=no
        for _ in $(seq 1 30); do
            if curl -sk --max-time 5 -o "$ACME/root.pem" https://127.0.0.1:15000/roots/0 \
                && grep -q 'BEGIN CERTIFICATE' "$ACME/root.pem" \
                && curl -s --max-time 5 -o /dev/null http://127.0.0.1:8055/; then
                up=yes
                break
            fi
            sleep 1
        done
        if [ "$up" != yes ]; then
            sed 's/^/    /' "$ACME/pebble.log" "$ACME/dns.log"
            die "the test authority did not start"
        fi
        # One name leads to the second server alone, one to the first
        # alone, one to both.
        record() {
            local host
            for host in "$1" "$1."; do
                curl -s --max-time 5 -o /dev/null -d "{\"host\":\"$host\", \"addresses\":[$2]}" http://127.0.0.1:8055/add-a \
                    || die "could not give $1 a DNS record"
            done
        }
        record one.stwide.example "\"$at2\""
        record two.stwide.example "\"$at1\""
        record both.stwide.example "\"$at1\", \"$at2\""
        # Both proxies ask this authority, not one of the internet.
        ask_authority() {
            "$1" 'cat > /etc/merkeb/caddy/st-authority.pem' < "$ACME/cert.pem" || die "could not give a server the test authority's certificate"
            "$1" "chmod 644 /etc/merkeb/caddy/st-authority.pem && cp -p /etc/caddy/Caddyfile /etc/caddy/Caddyfile.st-before \
                && sed -i '0,/^[[:space:]]*{[[:space:]]*\$/s##{\n\tacme_ca https://$2:14000/dir\n\tacme_ca_root /etc/merkeb/caddy/st-authority.pem#' /etc/caddy/Caddyfile \
                && grep -q acme_ca_root /etc/caddy/Caddyfile && systemctl restart caddy" \
                || die "could not point a server's proxy at the test authority"
        }
        ask_authority remote "$here1"
        ask_authority remote2 "$here2"
        got="$(wide_out remote2 / web 2)" || die "the app does not answer after its proxies were restarted: $got"

        for name in one two both; do
            inside "$WIDE/web" m domain add "$name.stwide.example" || die "could not add $name.stwide.example"
        done
        expect "each of them answers for both.stwide.example"
        added="$said"
        # What a name answers at an address, with a certificate of the
        # test authority for that name and nothing less.
        certified() {
            curl -s --max-time 15 --cacert "$ACME/root.pem" --resolve "$1:443:$2" "https://$1/" || true
        }
        for name in one two both; do
            for at in "$at1" "$at2"; do
                got=""
                for _ in $(seq 1 150); do
                    got="$(certified "$name.stwide.example" "$at")"
                    case "$got" in "service=web "*) break ;; esac
                    sleep 2
                done
                case "$got" in
                    "service=web "*) ;;
                    *)
                        { grep -E "stwide|rror" "$ACME/pebble.log" || true; } | tail -n 40 | sed 's/^/    /'
                        remote 'journalctl -u caddy --no-pager -n 40 2>/dev/null | cut -c1-400' | sed 's/^/    first: /' || true
                        remote2 'journalctl -u caddy --no-pager -n 40 2>/dev/null | cut -c1-400' | sed 's/^/    second: /' || true
                        die "the server at $at has no certificate of the authority for $name.stwide.example: $got"
                        ;;
                esac
            done
        done
        # Over plain HTTP each sends people on to HTTPS, and a question
        # of the authority that no server of the app knows is not found.
        for at in "$at1" "$at2"; do
            got="$(curl -s -o /dev/null --max-time 15 -w '%{http_code} %{redirect_url}' --resolve "both.stwide.example:80:$at" http://both.stwide.example/some/page?x=1 || true)"
            [ "$got" = "308 https://both.stwide.example/some/page?x=1" ] || die "plain HTTP at $at is not sent on to HTTPS: $got"
            got="$(curl -s -o /dev/null --max-time 15 -w '%{http_code}' --resolve "both.stwide.example:80:$at" http://both.stwide.example/.well-known/acme-challenge/nobody-asked || true)"
            [ "$got" = 404 ] || die "a question no server knows the answer to was answered $got at $at"
        done
        wide_certified=yes

        # `merkeb domain list` reads the DNS as this computer sees it.
        if sudo -n true 2>/dev/null; then
            shown="$(printf '%s\n' "$added" | sed -n 's/.*st-second  *\([0-9a-f][0-9a-f.:]*\).*/\1/p' | head -n 1)"
            [ -n "$shown" ] || die "the address of the second server is not shown"
            printf '%s one.stwide.example\n' "$shown" | sudo -n tee -a /etc/hosts >/dev/null
            status=0
            inside "$WIDE/web" m domain list || status=$?
            sudo -n sed -i '/ one\.stwide\.example$/d' /etc/hosts
            [ "$status" = 0 ] || die "could not list the domains"
            expect "leads to st-second only: a DNS record with "
            expect "main keeps it working when st-second is down"
        fi
    fi

    # The first server goes away: its proxy, its agent, the control
    # server and the apps. The second goes on answering for the domain.
    wide_units=""
    wide_sites=""
    for service in web api side; do
        id="$(sed -n 's/^id = "\(.*\)"/\1/p' "$WIDE/$service/merkeb.toml" | tr -d '-')"
        [ -n "$id" ] || die "the service $service has no id in merkeb.toml"
        wide_units="$wide_units 'merkeb-app-$id-*'"
        wide_sites="$wide_sites $id"
    done
    first_back() { remote "systemctl start caddy merkebd merkeb-agent" || true; }
    remote "systemctl stop merkebd merkeb-agent caddy && systemctl stop $wide_units" || { first_back; die "could not stop the first server"; }
    got="$(wide_out remote2 / web 1)" || { first_back; die "with the first server down, the second does not answer for the domain: $got"; }
    case "$got" in *"machine=$first_name "*) first_back; die "a server that is down answered: $got" ;; esac
    got="$(wide_out remote2 /api/x api 1)" || { first_back; die "with the first server down, a mounted service on the second does not answer: $got"; }
    # What runs on the first server alone is down with it, and says so
    # at once.
    code="$(remote2 "curl -sk -o /dev/null --max-time 30 -w '%{http_code}' --resolve st-wide.localhost:443:127.0.0.1 https://st-wide.localhost/side/y || true")"
    [ "$code" = 502 ] || { first_back; die "a service of the first server alone was answered $code while that server was down"; }
    if [ "$wide_certified" = yes ]; then
        got="$(certified both.stwide.example "$at2")"
        case "$got" in "service=web machine=$second_name "*) ;; *) first_back; die "with the first server down, the second does not answer for its certified domain: $got" ;; esac
    fi
    # The second server's agent starts again with nobody to ask: it
    # goes on as it was.
    remote2 'systemctl restart merkeb-agent' || { first_back; die "could not restart the agent of the second server"; }
    sleep 10
    got="$(wide_out remote2 / web 1)" || { first_back; die "the second server stopped answering when its agent started again without the control server: $got"; }
    remote2 "grep -q '^st-wide.localhost {' /etc/merkeb/caddy/apps.caddy" \
        || { first_back; die "the second server's agent dropped the domain when it could not ask the control server"; }

    # The first server comes back and takes its share again.
    remote "systemctl start caddy merkebd merkeb-agent" || die "could not start the first server again"
    for _ in $(seq 1 30); do
        if m whoami >/dev/null 2>&1; then break; fi
        sleep 1
    done
    got="$(wide_out remote2 / web 2)" || die "the first server is not used again after it came back: $got"
    got="$(wide_out remote2 /side/y side 1)" || die "a service of the first server is not reached again after it came back: $got"
    got="$(wide_out remote / web 2)" || die "the first server does not share requests out after it came back: $got"

    if [ "$wide_certified" = yes ]; then
        for on in remote remote2; do
            $on "cat /etc/caddy/Caddyfile.st-before > /etc/caddy/Caddyfile && rm -f /etc/caddy/Caddyfile.st-before /etc/merkeb/caddy/st-authority.pem" \
                || die "could not give a server's proxy its own settings back"
        done
        kill "$acme_pid" "$dns_pid" 2>/dev/null || true
        trap - EXIT
    fi
    # Deleted, the app is gone from both servers.
    for service in web api side; do
        inside "$WIDE/$service" m delete --yes || die "could not delete the service $service of the project on two servers"
    done
    if [ "$wide_certified" = yes ]; then
        remote 'systemctl restart caddy' || die "the first server's proxy did not start with its own settings"
        remote2 'systemctl restart caddy' || die "the second server's proxy did not start with its own settings"
    fi
    gone=no
    for _ in $(seq 1 30); do
        left=""
        for id in $wide_sites; do
            if remote2 "grep -q '$id' /etc/merkeb/caddy/apps.caddy || systemctl list-units --all --no-legend 'merkeb-app-$id-*' | grep -q ."; then
                left="$left $id"
            fi
        done
        if [ -z "$left" ] && ! remote2 "grep -q 'stwide' /etc/merkeb/caddy/apps.caddy" && ! remote "grep -q 'stwide' /etc/merkeb/caddy/apps.caddy"; then
            gone=yes
            break
        fi
        sleep 2
    done
    [ "$gone" = yes ] || die "a deleted app is still run or answered for on one of its servers:$left"

    m server remove st-second || die "could not remove the second server"
    m server uninstall "$SECOND" "${second_connection[@]}" --yes || die "the second server could not be uninstalled"
    remote2 '[ ! -e /etc/merkeb ] && [ ! -e /etc/systemd/system/merkeb-agent.service ] && [ ! -e /etc/apt/sources.list.d/merkeb-caddy.list ] && [ ! -e /usr/share/keyrings/merkeb-caddy.asc ]' \
        || die "merkeb left something on the second server"
else
    step "An app on two servers: skipped, SECOND names no second machine"
fi

# ── What the apps use ──────────────────────────────────────────────────────
step "What an app uses is read from the machine"
# Memory with the first reading, the processor with the second: it is the
# share of the time between two.
# A site is measured like any other app: a process of its own serves it.
for service in api web; do
    measured=""
    for _ in $(seq 1 40); do
        inside "$PROJECT/$service" m metrics >/dev/null || die "\`merkeb metrics\` failed"
        case "$said" in *"CPU     latest"*) measured=yes; break ;; esac
        sleep 5
    done
    printf '%s\n' "$said" | sed 's/^/    /'
    [ -n "$measured" ] || die "no reading of the processor arrived for $service"
    printf '%s\n' "$said" | grep -Eq 'Memory  latest [1-9][0-9.]* (MB|GB)' \
        || die "the memory of $service is not a megabyte or more"
    printf '%s\n' "$said" | grep -Eq 'CPU     latest [0-9]+\.[0-9]%' \
        || die "the processor use of $service is not a share"
done
inside "$PROJECT/api" refused metrics --hours 500
expect "kept for a week"

# ── Alerts ─────────────────────────────────────────────────────────────────
step "Being told when an app goes down, and when it is back"
# Where the alerts go: an app on the machine that keeps what it is sent.
# It also holds a switch the other app reads when it starts.
HOOK="$WORK/st-hook"
FRAIL="$WORK/st-frail"
mkdir -p "$HOOK" "$FRAIL"
cat > "$HOOK/server.py" <<'EOF'
import http.server, os, socketserver, threading

got = []
mail = []
state = {"broken": "no"}

class Smtp(socketserver.StreamRequestHandler):
    """A mail server that takes every mail and keeps it."""
    def handle(self):
        self.wfile.write(b"220 sink ESMTP\r\n")
        while True:
            line = self.rfile.readline()
            if not line:
                return
            word = line.split(b" ")[0].strip().upper()
            if word == b"EHLO":
                self.wfile.write(b"250-sink\r\n250 AUTH PLAIN LOGIN\r\n")
            elif word == b"AUTH":
                mail.append(line.decode().strip())
                self.wfile.write(b"235 welcome\r\n")
            elif word == b"DATA":
                self.wfile.write(b"354 go on\r\n")
                text = b""
                while True:
                    part = self.rfile.readline()
                    if not part or part == b".\r\n":
                        break
                    text += part
                mail.append(text.decode(errors="replace"))
                self.wfile.write(b"250 queued\r\n")
            elif word == b"QUIT":
                self.wfile.write(b"221 bye\r\n")
                return
            else:
                if word in (b"MAIL", b"RCPT"):
                    mail.append(line.decode().strip())
                self.wfile.write(b"250 ok\r\n")

socketserver.ThreadingTCPServer.allow_reuse_address = True
threading.Thread(
    target=socketserver.ThreadingTCPServer(("127.0.0.1", 18025), Smtp).serve_forever,
    daemon=True).start()

class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0"))).decode()
        if self.path == "/break":
            state["broken"] = "yes"
        elif self.path == "/mend":
            state["broken"] = "no"
        else:
            got.append(body)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"ok")

    def do_GET(self):
        body = state["broken"] if self.path == "/broken" else "\n".join(mail if self.path == "/mail" else got)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *args):
        pass

http.server.HTTPServer(("0.0.0.0", int(os.environ["PORT"])), Handler).serve_forever()
EOF
cat > "$HOOK/merkeb.toml" <<'EOF'
name = "st-hook"
runtime = "system"
command = "python3 server.py"
port = 18086
EOF
# An app that stops when asked to, and does not start while the switch is on.
cat > "$FRAIL/server.py" <<'EOF'
import http.server, os, sys, urllib.request

if urllib.request.urlopen("http://127.0.0.1:18086/broken", timeout=10).read() == b"yes":
    print("the switch is on: not starting")
    sys.exit(1)

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"frail")
        if self.path == "/crash":
            self.wfile.flush()
            os._exit(1)

    def log_message(self, *args):
        pass

http.server.HTTPServer(("0.0.0.0", int(os.environ["PORT"])), Handler).serve_forever()
EOF
cat > "$FRAIL/merkeb.toml" <<'EOF'
name = "st-frail"
runtime = "system"
command = "python3 server.py"
port = 18087
EOF
inside "$HOOK" m deploy || die "deploying the receiver of alerts failed"
inside "$FRAIL" m deploy || die "deploying the app that is to go down failed"

# Wait until the receiver was sent something that holds $1, asking $2 times.
told() {
    local got=""
    for _ in $(seq 1 "${2:-60}"); do
        got="$(answer 18086 /)"
        case "$got" in *"$1"*) return 0 ;; esac
        sleep 5
    done
    printf '%s\n' "$got" | sed 's/^/    /'
    die "nothing was sent that holds: $1"
}
# How many of the messages the receiver was sent hold $1.
times_told() { answer 18086 / | grep -c -- "$1" || true; }

m alerts || die "\`merkeb alerts\` failed"
expect "You are not told"
refused alerts add http://127.0.0.1:18099/nothing-listens
expect "so the alert was not added"
MERKEB_ALERT_URL=http://127.0.0.1:18086/hook m alerts add --name hook || die "could not add an alert"
expect "Alert 'hook' added"
told '"event":"test"' 6
m alerts || die "\`merkeb alerts\` failed"
expect "127.0.0.1"
case "$said" in *"/hook"*) die "the address of the alert is shown" ;; esac

# By email too: handed to a mail server, logged in as the one named.
# Wait until the mail server was handed something that holds $1.
mailed() {
    local got=""
    for _ in $(seq 1 "${2:-30}"); do
        got="$(answer 18086 /mail)"
        case "$got" in *"$1"*) return 0 ;; esac
        sleep 5
    done
    printf '%s\n' "$got" | sed 's/^/    /'
    die "no mail was handed over that holds: $1"
}
refused alerts add --email ops@example.com
expect "--smtp smtp.example.com"
refused alerts add --email ops@example.com --smtp 127.0.0.1:18099
expect "so the alert was not added"
MERKEB_SMTP_PASSWORD='p@ss:w/rd' m alerts add --name mail --email ops@example.com --email second@example.com \
    --smtp 127.0.0.1:18025 --smtp-user alerts@example.com || die "could not add an alert by email"
expect "Alert 'mail' added"
expect "(email)"
mailed 'RCPT TO:<ops@example.com>' 6
mailed 'RCPT TO:<second@example.com>' 1
mailed 'MAIL FROM:<alerts@example.com>' 1
mailed 'this is where st-admin is told' 1
# What it logged in with is what was given, whatever signs are in it.
mailed "AUTH PLAIN $(printf '\0alerts@example.com\0p@ss:w/rd' | base64)" 1
m alerts || die "\`merkeb alerts\` failed"
case "$said" in *'p@ss'*|*'p%40ss'*) die "the password of the mail account is shown" ;; esac
# A channel of Microsoft Teams is sent a card.
MERKEB_ALERT_URL=http://127.0.0.1:18086/hook m alerts add --name teams --format teams || die "could not add an alert for Teams"
expect "(teams)"
told '"contentType":"application/vnd.microsoft.card.adaptive"' 6

# It stops by itself once: it is started again, and that is told.
answer 18087 /crash >/dev/null
told '"event":"app_restarted"'
[ "$(answer 18087 /)" = "frail" ] || die "the app was not started again"

# It cannot start any more: after five tries it is down, and that is told.
remote "curl -s --max-time 10 -X POST http://127.0.0.1:18086/break" >/dev/null
answer 18087 /crash >/dev/null
told '"event":"app_down"' 90
told 'st-frail is down on'
mailed 'st-frail is down on' 12
told '"body":[{"text":"st-frail is down on' 12
inside "$FRAIL" m status || die "\`merkeb status\` failed"
expect "CRASHED"
# What broke it is mended: it comes back by itself, and that is told.
remote "curl -s --max-time 10 -X POST http://127.0.0.1:18086/mend" >/dev/null
told '"event":"app_recovered"' 60
[ "$(answer 18087 /)" = "frail" ] || die "the app did not come back"
[ "$(times_told '"event":"app_down"')" = "1" ] || die "the app going down was told more than once"
[ "$(times_told '"event":"app_recovered"')" = "1" ] || die "the app coming back was told more than once"
m alerts remove mail || die "could not remove the alert by email"
m alerts remove teams || die "could not remove the alert for Teams"

step "Scheduled jobs run when their time comes and when asked, and say when they fail"
JOBS="$WORK/st-jobs"
mkdir -p "$JOBS"
cat > "$JOBS/server.py" <<'EOF'
import http.server, os

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"jobs")

    def log_message(self, *args):
        pass

http.server.HTTPServer(("0.0.0.0", int(os.environ["PORT"])), Handler).serve_forever()
EOF
cat > "$JOBS/job.py" <<'EOF'
import os, sys, time

what = sys.argv[1]
print(
    "job %s as %s word=%s port=%s root=%s here=%s"
    % (
        what,
        os.environ.get("MERKEB_JOB"),
        os.environ.get("WORD"),
        os.environ.get("PORT"),
        "yes" if os.getuid() == 0 else "no",
        "yes" if os.path.exists("job.py") else "no",
    ),
    flush=True,
)
if what == "broken":
    print("no luck today", file=sys.stderr, flush=True)
    sys.exit(3)
if what in ("slow", "long"):
    time.sleep(900)
EOF
cat > "$JOBS/merkeb.toml" <<'EOF'
name = "st-jobs"
runtime = "system"
command = "python3 server.py"
port = 18088

[env]
WORD = "selam"

[jobs.tick]
schedule = "* * * * *"
command = "python3 job.py tick"

[jobs.report]
schedule = "0 0 1 1 *"
command = "python3 job.py report"

[jobs.broken]
schedule = "@yearly"
command = "python3 job.py broken"

[jobs.slow]
schedule = "@yearly"
command = "python3 job.py slow"
timeout = 2

[jobs.long]
schedule = "@yearly"
command = "python3 job.py long"
EOF
# A job on the clock of a time zone: once a day, at the minute that
# comes there in a little while. Kathmandu is five hours and three
# quarters ahead of UTC, so neither the hour nor the minute is UTC's.
zoned_at="$(TZ=Asia/Kathmandu date -d '+3 minutes' '+%-M %-H')"
zoned_utc="$(date -u -d '+3 minutes' '+%H:%M')"
cat >> "$JOBS/merkeb.toml" <<EOF

[jobs.zoned]
schedule = "$zoned_at * * *"
timezone = "Nowhere/City"
command = "python3 job.py zoned"
EOF
if inside "$JOBS" m deploy; then die "a job in a time zone that does not exist was deployed"; fi
expect "\`Nowhere/City\` is not a time zone"
sed -i.bak 's|^timezone = .*|timezone = "Asia/Kathmandu"|' "$JOBS/merkeb.toml" && rm -f "$JOBS/merkeb.toml.bak"
inside "$JOBS" m deploy || die "deploying the app with jobs failed"
inside "$JOBS" m jobs || die "\`merkeb jobs\` failed"
expect "tick"
expect "* * * * * (UTC)"
expect "$zoned_at * * * (Asia/Kathmandu)"
# Its next run is said in UTC, and is that very minute.
printf '%s\n' "$said" | grep '^ *zoned ' | grep -q " $zoned_utc " \
    || die "the job in a time zone is not due at $zoned_utc UTC"
expect "0 0 1 1 *"
expect "never"

# Asked for, it runs at once: in the release, as the app's own user and
# with what the app has around it. What it writes is in the app's log.
inside "$JOBS" m jobs run report || die "the job that was asked for did not run"
expect "The job 'report' finished in"
found=no
for _ in $(seq 1 20); do
    inside "$JOBS" m logs -n 200 >/dev/null || die "\`merkeb logs\` failed"
    case "$said" in
        *"job report as report word=selam port=18088 root=no here=yes"*) found=yes; break ;;
    esac
    sleep 2
done
[ "$found" = "yes" ] || die "what the job wrote is not in the log, or it ran as somebody else or somewhere else"
expect "Job report: python3 job.py report"
inside "$JOBS" m jobs runs report || die "\`merkeb jobs runs\` failed"
expect "asked for"
expect "finished in"

# One that fails says so, here and where the alerts go.
if inside "$JOBS" m jobs run broken; then die "a job that failed counted as fine"; fi
expect "did not end well: exit code 3"
told '"event":"job_failed"' 12
told 'The job broken of st-jobs on'
inside "$JOBS" m logs -n 200 >/dev/null || die "\`merkeb logs\` failed"
expect "no luck today"

# One that takes longer than it may is stopped, and nothing of it is left.
if inside "$JOBS" m jobs run slow; then die "a job that ran out of time counted as fine"; fi
expect "stopped after 2 s without finishing"
gone=no
for _ in $(seq 1 15); do
    if ! remote "pgrep -f 'job[.]py slow' >/dev/null"; then gone=yes; break; fi
    sleep 1
done
[ "$gone" = "yes" ] || die "the job that ran out of time is still running"

if inside "$JOBS" m jobs run nothing; then die "a job that does not exist ran"; fi
expect "st-jobs has no job named 'nothing'"

# When its minute comes, it runs by itself.
ran=no
for _ in $(seq 1 45); do
    inside "$JOBS" m jobs runs tick >/dev/null || die "\`merkeb jobs runs\` failed"
    case "$said" in *"on time"*"finished in"*) ran=yes; break ;; esac
    sleep 2
done
printf '%s\n' "$said" | sed 's/^/    /'
[ "$ran" = "yes" ] || die "the job that runs every minute did not run"
# The one on Kathmandu's clock runs when its minute comes there.
ran=no
for _ in $(seq 1 120); do
    inside "$JOBS" m jobs runs zoned >/dev/null || die "\`merkeb jobs runs\` failed"
    case "$said" in *"on time"*"finished in"*) ran=yes; break ;; esac
    sleep 2
done
printf '%s\n' "$said" | sed 's/^/    /'
[ "$ran" = "yes" ] || die "the job in a time zone did not run at its minute"
printf '%s\n' "$said" | grep "on time" | grep -q " $zoned_utc:0[0-5]  " \
    || die "the job in a time zone did not run at $zoned_utc UTC"
# At the start of its minute, not some time into it.
printf '%s\n' "$said" | grep "on time" | grep -Eq ':0[0-5]  ' || die "the job did not start as its minute began"
inside "$JOBS" m jobs || die "\`merkeb jobs\` failed"
expect "failed: exit code 3"

# A stopped app's jobs wait.
inside "$JOBS" m stop || die "could not stop the app with jobs"
inside "$JOBS" m jobs || die "\`merkeb jobs\` failed"
expect "app is stopped"
if inside "$JOBS" m jobs run report; then die "a job of a stopped app ran"; fi
expect "its jobs run only while it runs"
inside "$JOBS" m start || die "could not start the app with jobs"
for _ in $(seq 1 30); do
    [ "$(answer 18088 /)" != "jobs" ] || break
    sleep 1
done
[ "$(answer 18088 /)" = "jobs" ] || die "the app with jobs did not start again"

# One that is still running when the agent is restarted, below.
inside "$JOBS" m jobs run long --no-wait || die "could not ask for the long job"
running=no
for _ in $(seq 1 30); do
    if remote "pgrep -f 'job[.]py long' >/dev/null"; then running=yes; break; fi
    sleep 1
done
[ "$running" = "yes" ] || die "the long job did not start"

step "Being told when a server goes offline, and when it is back"
remote "systemctl stop merkeb-agent"
told '"event":"server_offline"' 60
told 'Its apps cannot be watched until it is back'
# Its apps keep running meanwhile.
[ "$(answer 18087 /)" = "frail" ] || die "the app stopped with the agent"
remote "systemctl start merkeb-agent"
told '"event":"server_online"' 36
# The job that was running when the agent went is not left running, and
# is not forgotten: it is on record as stopped.
found=no
for _ in $(seq 1 30); do
    inside "$JOBS" m jobs runs long >/dev/null || die "\`merkeb jobs runs\` failed"
    case "$said" in *"stopped: the agent was restarted while it ran"*) found=yes; break ;; esac
    sleep 2
done
printf '%s\n' "$said" | sed 's/^/    /'
[ "$found" = "yes" ] || die "the job that the agent's restart ended is not on record"
if remote "pgrep -f 'job[.]py long' >/dev/null"; then die "a job outlived the restart of the agent"; fi
[ "$(times_told '"event":"server_offline"')" = "1" ] || die "the server going offline was told more than once"
# Nothing else was made of it: no app went down for it.
[ "$(times_told '"event":"app_down"')" = "1" ] || die "an app was told to be down while only the agent was away"
m alerts || die "\`merkeb alerts\` failed"
case "$said" in *"did not arrive"*) die "a message did not arrive" ;; esac

m alerts test || die "\`merkeb alerts test\` failed"
[ "$(times_told '"event":"test"')" = "2" ] || die "the test message did not arrive"
m alerts remove hook || die "could not remove the alert"
m alerts || die "\`merkeb alerts\` failed"
expect "You are not told"
inside "$FRAIL" m delete --yes || die "could not delete the app that went down"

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

[jobs.hello]
schedule = "0 0 1 1 *"
command = "echo hello from the job"

[jobs.broken]
schedule = "@yearly"
command = "exit 3"
EOF
    inside "$DASH" m deploy || die "deploying the dashboard's app failed"
    sed -i.bak 's/dash 1/dash 2/' "$DASH/server.py" && rm -f "$DASH/server.py.bak"
    inside "$DASH" m deploy || die "the second deploy of the dashboard's app failed"

    step "The dashboard, clicked through in a browser"
    open_dashboard "$MERKEB_HOME" 4790
    if ! DASHBOARD_URL="$dashboard_url" APP=st-dash DATABASE=st_dash MYSQL_DATABASE=st_both_mysql REDIS_DATABASE=st_cache_redis MONGODB_DATABASE=st_docs_mongodb HOOK=http://127.0.0.1:18086/hook node "$HERE/dashboard-test.mjs"; then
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
    if ! DASHBOARD_URL="$dashboard_url" ROLE=user HOOK=http://127.0.0.1:18086/hook node "$HERE/dashboard-test.mjs"; then
        close_dashboard 4791
        die "the dashboard of a user does not work"
    fi
    close_dashboard 4791
fi
inside "$HOOK" m delete --yes || die "could not delete the receiver of alerts"

# ── After a restart, without the control server ────────────────────────────
step "The apps come back after a restart while the control server is down"
remote "systemctl stop merkebd merkeb-agent; systemctl stop 'merkeb-app-*' 2>/dev/null; systemctl start merkeb-agent"
came_back=no
for _ in $(seq 1 30); do
    if [ "$(status_of 18081 /)" = "200" ] && [ "$(status_of 18082 /)" = "200" ] && [ "$(status_of 18088 /)" = "200" ] \
        && [ "$(answer 18090 /)" = "$MOVED" ] && [ "$(answer 18091 /)" = "$TWICE" ] \
        && [ "$(box version "$(box_port_now)")" = "2" ]; then
        came_back=yes
        break
    fi
    sleep 1
done
if [ "$came_back" != "yes" ]; then
    remote "systemctl start merkebd"
    die "the apps did not start without the control server"
fi
# A job whose minute comes while the control server is away runs all the
# same, and is on record once the server is back.
minute="$(remote "date -u -d '+70 seconds' '+%Y-%m-%d %H:%M'")"
for _ in $(seq 1 90); do
    [ "$(remote "date -u '+%Y-%m-%d %H:%M:%S'")" \< "$minute:08" ] || break
    sleep 2
done
remote "systemctl start merkebd"
for _ in $(seq 1 30); do
    if m whoami >/dev/null 2>&1; then break; fi
    sleep 1
done
found=no
for _ in $(seq 1 30); do
    if inside "$JOBS" m jobs runs tick >/dev/null; then
        case "$said" in *"$minute:0"*) found=yes; break ;; esac
    fi
    sleep 2
done
printf '%s\n' "$said" | sed 's/^/    /'
[ "$found" = "yes" ] || die "the job of $minute, when the control server was away, is not on record"
inside "$JOBS" m delete --yes || die "could not delete the app with jobs"

# ── Who did what ───────────────────────────────────────────────────────────
step "The audit trail"
m audit -n 1000 || die "could not read the audit trail"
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
        /etc/systemd/system/merkeb-agent.service /etc/systemd/system/caddy.service.d/merkeb.conf \
        /etc/apt/sources.list.d/merkeb-caddy.list /usr/share/keyrings/merkeb-caddy.asc; do
        [ ! -e "$path" ] || left="$left $path"
    done
    [ -z "$(getent passwd | grep -E "^(mkb-|merkeb[:-])")" ] || left="$left users"
    [ -z "$(systemctl list-units --all --plain --no-legend "merkeb*" | grep -v "not-found")" ] || left="$left units"
    ! grep -qs merkeb /etc/caddy/Caddyfile || left="$left Caddyfile"
    # MariaDB came with merkeb on this machine, and goes with it.
    for path in /var/lib/mysql /etc/my.cnf.d/merkeb.cnf /etc/mysql/mariadb.conf.d/99-merkeb.cnf; do
        [ ! -e "$path" ] || left="$left $path"
    done
    ! command -v mariadbd >/dev/null 2>&1 && [ ! -x /usr/sbin/mariadbd ] && [ ! -x /usr/libexec/mariadbd ] || left="$left mariadb"
    # So did Redis, unless one was here before.
    if [ -z "'"$had_redis"'" ]; then
        ! command -v redis-server >/dev/null 2>&1 && ! command -v valkey-server >/dev/null 2>&1 || left="$left redis"
        for path in /var/lib/redis /var/lib/valkey /etc/redis /etc/valkey; do
            [ ! -e "$path" ] || left="$left $path"
        done
    fi
    [ -z "$(ls /etc/systemd/system/merkeb-redis-*.service 2>/dev/null)" ] || left="$left redis-units"
    # MongoDB came with merkeb, and is nobody else to keep.
    [ ! -e /etc/systemd/system/merkeb-mongodb.service ] || left="$left mongodb-unit"
    ! pgrep -x mongod >/dev/null 2>&1 || left="$left mongod-running"
    # Podman came with merkeb too, unless one was here before. Nothing of
    # the containers is left, mounted or running.
    if [ -z "'"$had_podman"'" ]; then
        ! command -v podman >/dev/null 2>&1 || left="$left podman"
        [ ! -e /var/lib/containers ] || left="$left /var/lib/containers"
    fi
    ! grep -Eq " (/var/lib/merkeb|/run/merkeb)" /proc/mounts || left="$left mounts"
    [ ! -e /run/merkeb ] || left="$left /run/merkeb"
    ! pgrep -f "[p]ython3 serve.py" >/dev/null 2>&1 || left="$left container-running"
    ! pgrep -x conmon >/dev/null 2>&1 || [ -n "'"$had_podman"'" ] || left="$left conmon-running"
    [ -n "'"$had_init"'" ] || [ -n "'"$had_podman"'" ] || ! command -v catatonit >/dev/null 2>&1 || left="$left catatonit"
    ! pgrep -x redis-server >/dev/null 2>&1 && ! pgrep -x valkey-server >/dev/null 2>&1 || [ -n "'"$had_redis"'" ] || left="$left redis-running"
    if command -v psql >/dev/null 2>&1; then
        stamped="$(runuser -u postgres -- sh -c "psql -X -q -tA -c \"SELECT count(*) FROM pg_shdescription WHERE description LIKE '"'"'merkeb:%'"'"'\"" 2>/dev/null || echo 0)"
        [ "$stamped" = "0" ] || left="$left databases"
    fi
    [ -z "$left" ] || { echo "still there:$left"; exit 1; }
' || die "uninstall left things behind"
[ "$(status_of 18081 /)" != "200" ] || die "an app still answers after uninstall"

rm -rf "$WORK"
printf '\nPASSED: set up, deployed, backed up, rolled back, deployed on a push, restarted, audited, uninstalled.\n'
