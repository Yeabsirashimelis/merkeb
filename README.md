# merkeb

Deploy apps to your own servers with one command.

*Merkeb* (መርከብ) is the Amharic word for "ship".

merkeb is a small platform you install on a Linux machine you control: a
VPS, a home server, a spare computer. There is no hosting account and no
per-app bill: the servers are yours. Three commands take you from a fresh
server to a running app:

```sh
curl -fsSL https://raw.githubusercontent.com/Yeabsirashimelis/merkeb/master/install.sh | sh   # 1. the CLI, on your computer
merkeb setup root@203.0.113.10    # 2. your server, once
merkeb deploy                     # 3. in your project
```

You do not write a config file, install Node.js or Python on the server,
create a database, pick ports or set up certificates. `merkeb deploy` looks
at the project and does those things. This is a project with a Next.js
front end and an API that uses PostgreSQL, deployed for the first time:

```
$ merkeb deploy
✔ Found 2 services in shop

→ backend: Hono
  runtime  node@24 (installed on the server for you)
  build    npm ci --include=dev && npx prisma generate && npm run build
  release  npx prisma migrate deploy (runs before each start)
  command  npm start
  database PostgreSQL (created on the server for you, backed up daily)

→ frontend: Next.js
  runtime  node@24 (installed on the server for you)
  build    npm ci --include=dev && npm run build
  command  npm start
  serves   backend under /api
  env      NEXT_PUBLIC_API_URL = ${url}/api

✔ Database 'shop_backend' is ready. The app finds it in DATABASE_URL.
✔ shop-backend is running (release v1)
✔ shop-frontend is running (release v1)

✔ shop is live:
  backend      https://shop-backend.203.0.113.10.sslip.io
  frontend     https://shop-frontend.203.0.113.10.sslip.io
```

## What you get

- **Deploys with no configuration.** merkeb recognises Node.js, Python, Go
  and Rust projects and the common frameworks, and works out the build,
  the migrations and the start command. What it decided is written to
  `merkeb.toml`, which you can edit.
- **The right runtime, installed for you.** The Node.js, Python, Go, Rust,
  Bun or Deno version the project asks for is installed on the server by
  the first deploy that needs it.
- **A working HTTPS address at once.** Every app gets
  `https://<app>.<server-ip>.sslip.io` with a real certificate, and your
  own domains with one more command.
- **Databases.** A project that uses PostgreSQL gets a database on the
  server, backed up every day, with `merkeb db backup`, `restore` and
  `download` when you need them.
- **Front end and API together.** A project with several services deploys
  from its root, and the `localhost` addresses the services use to find
  each other are replaced with the real ones.
- **Secrets** encrypted on the server and out of your repository. A local
  `.env` is offered for import on the first deploy and never uploaded.
- **Crash recovery and health checks**: apps are restarted with a growing
  delay, restarted when they stop answering, and come back by themselves
  after a reboot.
- **Rollback** to any recent release in seconds, without uploading anything.
- **Logs** streamed to your terminal with `merkeb logs -f`.
- **Static sites** served straight from the build output.
- **Several servers and several users**. Each user sees only their own apps.

Apps run directly on the server as ordinary processes: no Docker, no Git
server, no SSH session. Anything that starts with a command works.

## Quick start

You need a Linux server with systemd that you can reach over SSH as root (or
as a user with passwordless sudo), with ports 80, 443 and 8443 open in its
firewall. A machine with 1 GB of memory is enough to start.

**1. Install the CLI on your computer**

Linux and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/Yeabsirashimelis/merkeb/master/install.sh | sh
```

Windows (works from PowerShell, cmd, Nushell and Git Bash):

```sh
powershell -NoProfile -ExecutionPolicy Bypass -Command "irm https://raw.githubusercontent.com/Yeabsirashimelis/merkeb/master/install.ps1 | iex"
```

**2. Set up your server**

```sh
merkeb setup root@203.0.113.10
```

This installs merkeb on the server over SSH, asks you to choose an
administrator username and password, and logs you in. It takes a few
minutes and is done once per server. A server with less than 2 GB of memory
also gets 2 GB of swap space, so builds are not killed for lack of memory
(`--no-swap` skips this).

**3. Deploy**

```sh
cd my-project
merkeb deploy
```

The first deploy:

- works out how to build and run the project (see
  [what merkeb recognises](#what-merkeb-recognises)) and writes it to
  `merkeb.toml`;
- installs the [runtime](#runtimes) the project needs;
- creates a PostgreSQL [database](#databases) if the project uses one;
- offers to store the values of a `.env` file as encrypted secrets. Example
  values such as `your-api-key` are left out, and a placeholder
  `JWT_SECRET` or `SESSION_SECRET` is replaced by a generated one;
- builds the project, runs its migrations and starts it;
- prints its address, for example
  `https://my-project.203.0.113.10.sslip.io`. It needs no DNS setup and has
  a real certificate, usually within a minute.

Later deploys are the same command. `merkeb init` writes `merkeb.toml`
without deploying, if you want to look first.

**Use your own domain**

Point the domain's DNS at the server, then:

```sh
merkeb domain add shop.example.com
```

`https://shop.example.com` works as soon as the certificate is issued,
usually within a minute.

## Commands

| Command | What it does |
| --- | --- |
| `merkeb setup user@host` | Install merkeb on your first server and log in |
| `merkeb init` | Create `merkeb.toml` for the project in this directory |
| `merkeb deploy` | Upload this project, build it and run it. At the root of a project with several services: all of them |
| `merkeb status` | Status, health, release and URLs of this app |
| `merkeb apps` | All your apps |
| `merkeb logs [-f] [-n 200]` | Show output; `-f` keeps following |
| `merkeb restart` / `stop` / `start` | Control the app without uploading |
| `merkeb releases` | Releases kept on the server |
| `merkeb rollback [version]` | Go back to the previous (or a given) release |
| `merkeb env set KEY=VALUE` / `list` / `remove` | Plain settings, stored in `merkeb.toml` |
| `merkeb secret set NAME[=VALUE]` / `list` / `remove` | Encrypted settings, stored on the server |
| `merkeb domain add name` / `list` / `remove` | Domains served over HTTPS |
| `merkeb db create` / `list` / `backup` / `restore` / … | [Databases](#databases) on the server |
| `merkeb delete` | Stop the app and delete it |
| `merkeb server add name user@host` | Add another server |
| `merkeb server list` / `remove` / `upgrade user@host` | Manage servers |
| `merkeb user add -u name` / `list` | Accounts (administrators only) |
| `merkeb login` / `logout` / `whoami` | Your session |
| `merkeb version` / `upgrade` | Show versions; update the CLI |

Every command has `--help`.

## merkeb.toml

The first deploy (or `merkeb init`) writes this file by looking at your
project. Edit it freely.

```toml
name = "shop"
runtime = "node@22"            # optional: installed on the server for you
build = "npm ci && npm run build"   # optional: runs once per deploy
release = "npx prisma migrate deploy"   # optional: runs after the build, before the start
command = "npm start"          # how to start the app
port = 3000                    # optional: only for apps that listen on a fixed port
health_path = "/healthz"       # optional: must answer 2xx when the app is healthy
stop_timeout = 10              # optional: seconds between SIGTERM and SIGKILL

[env]
NODE_ENV = "production"
```

The app is started with `PORT` set to the port it must listen on, plus
everything in `[env]` and every secret. Secrets win when a name appears in
both. Without `port`, the server picks a free port for the app and keeps it
across deploys, so several apps on one server never collide.

A site that is only files once built has `static` instead of `command`:

```toml
name = "docs"
runtime = "node@22"
build = "npm ci && npm run build"
static = "dist"                # serve this directory; "." for the project itself
```

Unknown paths get `index.html`, as single-page apps need, or `404.html`
when the site has one. Dotfiles and `merkeb.toml` are never served.

Files listed in `.gitignore` or `.merkebignore` are not uploaded, and neither
are `.git`, `node_modules`, `target`, `__pycache__`, virtual environments,
`.env` and `.env.local`.
`id` and `server` are added to `merkeb.toml` on the first deploy so later
deploys update the same app.

### Projects with several services

A project with a front end and an API in sibling directories deploys from its
root with the same `merkeb deploy`. Each directory that holds an app becomes
a service with its own `merkeb.toml`, and the root gets one that names them:

```toml
name = "shop"
services = ["backend", "frontend"]
```

merkeb then looks for the `http://localhost:<port>` addresses the services
use to find each other during development, and replaces each one that is the
fallback or value of an environment variable:

```toml
# frontend/merkeb.toml
[mounts]
"/api" = "backend"             # /api on this app's address goes to the backend

[env]
NEXT_PUBLIC_API_URL = "${url}/api"   # was http://localhost:3001/api
```

`${url}` is the app's own address and `${backend.url}` that of another
service. Serving the API under a path of the front end's address keeps the
browser on one origin, so nothing cross-origin has to be configured. When the
front end has routes of its own under that path, it gets `${backend.url}`
instead. An address written straight into the code, with no environment
variable, cannot be changed from outside: merkeb points it out when it
matters.

Other commands (`logs`, `secret`, `rollback` and so on) work inside a
service's directory, on that service.

### Databases

An app that uses PostgreSQL gets a database on its own server:

```toml
database = "postgres"
```

The first `merkeb deploy` writes that line when it sees PostgreSQL in the
project (a Prisma schema, the `pg`, `psycopg` or `asyncpg` packages, a
`postgres://` address in `.env`, and so on) and no address of a database
hosted elsewhere. It then creates the database, named after the app, and
gives the app its address in `DATABASE_URL`. PostgreSQL itself is installed
on the server the first time a database is needed. Pass `--no-database` to
skip all of this.

The database listens on the server only, not on the internet, has its own
user and password, and cannot be opened by the users of other databases.
Deleting an app leaves its database alone; only `merkeb db delete` removes
one.

| Command | What it does |
| --- | --- |
| `merkeb db create [name]` | Create a database. Without a name: the one of the app in this directory |
| `merkeb db list` | Your databases, the apps using them, the last backup |
| `merkeb db backup [--download [file]]` | Back up now, and optionally save the backup on your computer |
| `merkeb db backups` | The backups kept on the server |
| `merkeb db download [backup] [--to file]` | Save the newest (or a given) backup on your computer |
| `merkeb db restore --backup <id>` | Replace the contents with a backup |
| `merkeb db restore --file <dump>` | Replace the contents with a dump from your computer |
| `merkeb db connect [name]` / `disconnect` | Give the app in this directory a database's address, or stop |
| `merkeb db url` | Print the address, password included |
| `merkeb db delete <name>` | Delete a database, its contents and its backups |

Commands that take no name work on the database of the app in the current
directory.

**Backups.** Every database is backed up once a day and the last seven
daily backups are kept. Backups you ask for are kept until the database is
deleted. They are stored by `merkebd` under `/var/lib/merkeb/server/backups`
in `pg_dump`'s archive format, so a downloaded backup can be loaded anywhere
with `pg_restore`. Backups on the same disk do not survive losing the
server: download one now and then, or copy that directory elsewhere.

**Restores.** Before a restore changes anything, what the database holds
is saved as a backup, and the command prints how to go back to it. `--file`
takes an archive made by `pg_dump -Fc` or plain SQL, gzipped or not, which
is how you move an existing database in. Statements a dump from elsewhere
contains that do not apply here, such as other owners, are skipped and
reported.

### What merkeb recognises

| Project | Found by | What it does |
| --- | --- | --- |
| Node.js | `package.json` | Installs with npm, pnpm, yarn or bun, whichever the lockfile or `packageManager` says; runs the `build` script; starts with the `start` script |
| Next.js, Nuxt, NestJS, Express, Hono and the like | their package | The same, started with their production server |
| Prisma | `prisma` in `package.json` | `prisma generate` during the build; `prisma migrate deploy` before each start when the project has migrations |
| Vite, Create React App, Astro, Vue CLI, Gatsby, Docusaurus, Eleventy, Next.js with `output: "export"` | their package and no server of their own | Builds, then serves the output directory as a static site |
| Plain HTML | `index.html` | Serves the directory |
| Django | `manage.py` | `migrate` before each start; gunicorn when it is in the requirements |
| FastAPI, Flask | `FastAPI(` or `Flask(` in the code | uvicorn or gunicorn when present, their own runner otherwise |
| Other Python | `requirements.txt`, `pyproject.toml`, `main.py` | A virtual environment per release; runs the entry file |
| Go | `go.mod` | `go build`, runs the binary |
| Rust | `Cargo.toml` | `cargo build --release`, runs the binary |

Anything else works too: write `command` (and `build`) yourself.

### Addresses

A new app gets `<name>.<server ip>.sslip.io` on its first deploy, when the
server has a public IPv4 address. [sslip.io](https://sslip.io) is a public
DNS service that answers such a name with the address inside it. `merkeb
deploy --no-domain` skips it, `merkeb domain remove` takes it away, and
`merkeb domain add` with no name gives it (back) to an app. Your own domains
work next to it or instead of it.

### Runtimes

`runtime` names the language your app needs and its version. The first
deploy that asks for a version installs it on the server, in merkeb's own
directory, without touching anything else on the machine. Later deploys
reuse it.

| Runtime | Example | Version taken from |
| --- | --- | --- |
| Node.js | `node@22` | `.nvmrc`, `.node-version`, `engines.node` in `package.json` |
| Python | `python@3.12` | `.python-version`, `runtime.txt` |
| Go | `go@1.23` | the `go` line in `go.mod` |
| Rust | `rust@stable` | `rust-toolchain.toml`, `rust-toolchain` |
| Bun, Deno | `bun@latest`, `deno@latest` | |
| pnpm, Yarn | `node@24, pnpm@9` | `packageManager` in `package.json`, the lockfile |

`merkeb init` fills this in from the files in the last column, and picks a
current version when the project does not say. Write several separated by
commas when an app needs more than one (`"python@3.12, node@22"`), and
`"system"` to run with what is already installed on the server.

## How it works

Three programs make up merkeb:

- **`merkeb`**, the CLI on your computer.
- **`merkebd`**, the control server. It stores users, apps, releases, secrets
  and logs in a single SQLite database, and serves the API over HTTPS.
- **`merkeb-agent`**, which runs on every server that hosts apps. It asks
  `merkebd` what should be running, downloads and builds releases, supervises
  the processes, and reports their state and output.

`merkeb setup` installs `merkebd` and an agent on your first server.
`merkeb server add` installs only an agent on further servers; they connect out
to the first one, so they need no open ports of their own besides 80 and 443
for the apps.

The agent keeps Caddy's configuration in step with your domains. Caddy
terminates HTTPS and forwards each domain to its app's port.

## Security

- The CLI and the agents talk to `merkebd` over TLS. `merkeb setup` has the
  server generate its own certificate, and the CLI and agents accept only
  that exact certificate, so no domain or certificate authority is needed.
- Passwords are stored as bcrypt hashes. Agent keys are stored as SHA-256
  digests and shown once.
- Secrets are encrypted with ChaCha20-Poly1305 under a key kept in a separate
  file (`/var/lib/merkeb/server/master_key`). The API never returns them.
  Back that file up together with the database: without it secrets cannot be
  read.
- The first account registered on a server is its administrator. After that,
  registration is closed and the administrator adds accounts with
  `merkeb user add`.
- Databases accept connections from the server itself only. Each has its
  own user and a generated password, kept encrypted like a secret, and other
  databases' users cannot connect to it. The agent creates them as a
  PostgreSQL role that may create roles and databases and is not a
  superuser. The one thing it may run as root is the fixed script that
  installs PostgreSQL (`/usr/local/lib/merkeb/install-postgres`).
- Apps run as the unprivileged `merkeb` user. They are not isolated from
  each other: only give accounts to people you would give a shell on the
  server.

## Upgrading

```sh
merkeb upgrade                         # the CLI
merkeb server upgrade root@203.0.113.10   # each server
```

Apps restart when their server's agent restarts.

## Files on a server

| Path | Contents |
| --- | --- |
| `/usr/local/bin/merkebd`, `merkeb-agent` | The programs |
| `/etc/merkeb/` | `merkebd.env`, `agent.toml`, the pinned certificate, Caddy site files |
| `/var/lib/merkeb/server/` | merkeb's own records, uploaded releases, database backups, TLS certificate, keys |
| `/var/lib/merkeb/agent/` | Unpacked releases of the apps on this server, and the runtimes installed for them |

Services: `merkebd`, `merkeb-agent` and `caddy`. Their logs are in
`journalctl -u <service>`.

To remove merkeb from a server:

```sh
systemctl disable --now merkeb-agent merkebd
rm -rf /etc/systemd/system/merkeb*.service /usr/local/bin/merkebd /usr/local/bin/merkeb-agent \
       /etc/merkeb /var/lib/merkeb
userdel merkeb
```

## Running it by hand

The installer is the easy path, but the programs are ordinary binaries and
run on Linux, macOS and Windows.

```sh
# Control server (HTTP on localhost by default)
merkebd

# First account, a server record and its key
merkeb register -u admin --server http://127.0.0.1:8080
merkeb server create my-machine

# Agent, on the machine that should run apps
merkeb-agent --server http://127.0.0.1:8080 --api-key merkeb_agent_...
```

`merkebd` settings (environment variables):

| Variable | Default | Meaning |
| --- | --- | --- |
| `MERKEB_BIND` | `127.0.0.1:8080` | Address to listen on |
| `MERKEB_DATA_DIR` | `~/.merkebd` | Database, releases and keys |
| `MERKEB_TLS` | `off` | `auto` for a self-signed certificate, `on` for your own |
| `MERKEB_TLS_HOSTS` | | Names and addresses for the `auto` certificate |
| `TLS_CERT_PATH`, `TLS_KEY_PATH` | | Certificate and key for `MERKEB_TLS=on` |
| `JWT_SECRET` | generated | Signing key for login tokens |
| `MERKEB_MASTER_KEY` | generated | 64 hex characters; encrypts secrets |
| `MERKEB_OPEN_REGISTRATION` | off | Let anyone register an account |
| `MERKEB_MAX_UPLOAD_MB` | `512` | Largest release archive |
| `MERKEB_KEEP_RELEASES` | `10` | Releases kept per app for rollback |

Agent settings are in [agent.toml.example](agent.toml.example).

## Limits to know about

- The one-command installer supports Linux servers with systemd. On Windows
  and macOS the agent runs when started by hand, without the proxy setup.
- On Windows, apps are stopped immediately rather than asked to shut down
  first.
- Apps restart when the agent restarts, including on upgrades.
- Every release runs in a fresh directory. Files an app writes next to its
  code, such as uploads or a SQLite file, are gone after the next deploy:
  keep such data in a database, or in a directory outside the app's own.
- A deploy stops the running release before it builds the new one, so a
  build that fails leaves the app down until `merkeb rollback` or the next
  deploy.
- Databases are PostgreSQL, on the same server as the app. Installing it
  automatically is tested on Ubuntu; the installer also covers Fedora-like
  and Arch-like systems.
- One process per app: there is no scaling across servers or zero-downtime
  switch between releases yet.

## Building from source

```sh
cargo build --release
cargo test --workspace     # the end-to-end test needs Node.js
```

The binaries are `target/release/merkeb`, `merkebd` and `merkeb-agent`.

## License

Copyright 2026 Yeabsirashimelis.

merkeb is released under the [Apache License 2.0](LICENSE). You may use, change
and share it, as long as you keep the copyright and license notices.
