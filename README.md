# oxide-paas

Deploy apps to your own servers with one command.

oxide-paas is a small platform you install on a Linux machine you control: a
VPS, a home server, a spare computer. After that, `paas deploy` in a project
directory uploads the code, builds it, starts it, restarts it if it crashes,
and puts it behind HTTPS on your domain. There is no hosting account and no
per-app bill: the servers are yours.

```
$ paas deploy
→ Packing shop…
→ Uploading release v3 (41 files, 212 KB)…
→ Waiting for the app to start…
12:04:10 sys Building: npm install
12:04:16 sys Starting: npm start
12:04:17 sys Listening on port 3000, health check /healthz passed
✔ shop is running (release v3)
  https://shop.example.com
```

## What you get

- **One-command deploys** from your laptop. No Git server, no Docker, no SSH
  session: the CLI packs the directory and the server does the rest.
- **Automatic HTTPS** for your domains, with certificates issued and renewed
  by Caddy.
- **Crash recovery**: apps are restarted with a growing delay, and come back
  by themselves after a server reboot.
- **Health checks**: an app that stops answering is restarted.
- **Rollback** to any recent release in seconds, without uploading anything.
- **Encrypted secrets** that stay on the server and out of your repository.
- **Logs** streamed to your terminal with `paas logs -f`.
- **Several servers and several users**. Each user sees only their own apps.

Apps run directly on the server as ordinary processes, so anything that
starts with a command works: Node.js, Python, Go, Rust, a static binary.

## Quick start

You need a Linux server with systemd that you can reach over SSH as root (or
as a user with passwordless sudo), and whatever your apps need to build and
run installed on it (for example Node.js).

**1. Install the CLI on your computer**

Linux and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/Yeabsirashimelis/oxide-paas/master/install.sh | sh
```

Windows (works from PowerShell, cmd, Nushell and Git Bash):

```sh
powershell -NoProfile -ExecutionPolicy Bypass -Command "irm https://raw.githubusercontent.com/Yeabsirashimelis/oxide-paas/master/install.ps1 | iex"
```

**2. Set up your server**

```sh
paas setup root@203.0.113.10
```

This installs everything on the server over SSH, asks you to choose an
administrator username and password, and logs you in. It takes about a
minute. Open ports 80, 443 and 8443 in the server's firewall.

**3. Deploy an app**

```sh
cd my-project
paas init       # writes paas.toml: name, start command, build command, port
paas deploy
```

**4. Give it a domain**

Point the domain's DNS at the server, then:

```sh
paas domain add shop.example.com
```

`https://shop.example.com` works as soon as the certificate is issued,
usually within a minute.

## Commands

| Command | What it does |
| --- | --- |
| `paas setup user@host` | Install oxide-paas on your first server and log in |
| `paas init` | Create `paas.toml` for the project in this directory |
| `paas deploy` | Upload this project, build it and run it |
| `paas status` | Status, health, release and URLs of this app |
| `paas apps` | All your apps |
| `paas logs [-f] [-n 200]` | Show output; `-f` keeps following |
| `paas restart` / `stop` / `start` | Control the app without uploading |
| `paas releases` | Releases kept on the server |
| `paas rollback [version]` | Go back to the previous (or a given) release |
| `paas env set KEY=VALUE` / `list` / `remove` | Plain settings, stored in `paas.toml` |
| `paas secret set NAME[=VALUE]` / `list` / `remove` | Encrypted settings, stored on the server |
| `paas domain add name` / `list` / `remove` | Domains served over HTTPS |
| `paas delete` | Stop the app and delete it |
| `paas server add name user@host` | Add another server |
| `paas server list` / `remove` / `upgrade user@host` | Manage servers |
| `paas user add -u name` / `list` | Accounts (administrators only) |
| `paas login` / `logout` / `whoami` | Your session |
| `paas version` / `upgrade` | Show versions; update the CLI |

Every command has `--help`.

## paas.toml

`paas init` writes this file by looking at your project. Edit it freely.

```toml
name = "shop"
command = "npm start"          # how to start the app
build = "npm install"          # optional: runs on the server before the first start
port = 3000                    # the port your app listens on
health_path = "/healthz"       # optional: must answer 2xx when the app is healthy
stop_timeout = 10              # optional: seconds between SIGTERM and SIGKILL

[env]
NODE_ENV = "production"
```

The app is started with `PORT` set to the port above, plus everything in
`[env]` and every secret. Secrets win when a name appears in both.

Files listed in `.gitignore` or `.paasignore` are not uploaded, and neither
are `.git`, `node_modules`, `target`, `__pycache__` or virtual environments.
`id` and `server` are added to `paas.toml` on the first deploy so later
deploys update the same app.

## How it works

Three programs make up oxide-paas:

- **`paas`**, the CLI on your computer.
- **`paasd`**, the control server. It stores users, apps, releases, secrets
  and logs in a single SQLite database, and serves the API over HTTPS.
- **`paas-agent`**, which runs on every server that hosts apps. It asks
  `paasd` what should be running, downloads and builds releases, supervises
  the processes, and reports their state and output.

`paas setup` installs `paasd` and an agent on your first server.
`paas server add` installs only an agent on further servers; they connect out
to the first one, so they need no open ports of their own besides 80 and 443
for the apps.

The agent keeps Caddy's configuration in step with your domains. Caddy
terminates HTTPS and forwards each domain to its app's port.

## Security

- The CLI and the agents talk to `paasd` over TLS. `paas setup` has the
  server generate its own certificate, and the CLI and agents accept only
  that exact certificate, so no domain or certificate authority is needed.
- Passwords are stored as bcrypt hashes. Agent keys are stored as SHA-256
  digests and shown once.
- Secrets are encrypted with ChaCha20-Poly1305 under a key kept in a separate
  file (`/var/lib/oxide-paas/server/master_key`). The API never returns them.
  Back that file up together with the database: without it secrets cannot be
  read.
- The first account registered on a server is its administrator. After that,
  registration is closed and the administrator adds accounts with
  `paas user add`.
- Apps run as the unprivileged `oxide-paas` user. They are not isolated from
  each other: only give accounts to people you would give a shell on the
  server.

## Upgrading

```sh
paas upgrade                         # the CLI
paas server upgrade root@203.0.113.10   # each server
```

Apps restart when their server's agent restarts.

## Files on a server

| Path | Contents |
| --- | --- |
| `/usr/local/bin/paasd`, `paas-agent` | The programs |
| `/etc/oxide-paas/` | `paasd.env`, `agent.toml`, the pinned certificate, Caddy site files |
| `/var/lib/oxide-paas/server/` | Database, uploaded releases, TLS certificate, keys |
| `/var/lib/oxide-paas/agent/` | Unpacked releases of the apps on this server |

Services: `oxide-paasd`, `oxide-paas-agent` and `caddy`. Their logs are in
`journalctl -u <service>`.

To remove oxide-paas from a server:

```sh
systemctl disable --now oxide-paas-agent oxide-paasd
rm -rf /etc/systemd/system/oxide-paas*.service /usr/local/bin/paasd /usr/local/bin/paas-agent \
       /etc/oxide-paas /var/lib/oxide-paas
userdel oxide-paas
```

## Running it by hand

The installer is the easy path, but the programs are ordinary binaries and
run on Linux, macOS and Windows.

```sh
# Control server (HTTP on localhost by default)
paasd

# First account, a server record and its key
paas register -u admin --server http://127.0.0.1:8080
paas server create my-machine

# Agent, on the machine that should run apps
paas-agent --server http://127.0.0.1:8080 --api-key paas_agent_...
```

`paasd` settings (environment variables):

| Variable | Default | Meaning |
| --- | --- | --- |
| `PAAS_BIND` | `127.0.0.1:8080` | Address to listen on |
| `PAAS_DATA_DIR` | `~/.oxide-paas` | Database, releases and keys |
| `PAAS_TLS` | `off` | `auto` for a self-signed certificate, `on` for your own |
| `PAAS_TLS_HOSTS` | | Names and addresses for the `auto` certificate |
| `TLS_CERT_PATH`, `TLS_KEY_PATH` | | Certificate and key for `PAAS_TLS=on` |
| `JWT_SECRET` | generated | Signing key for login tokens |
| `PAAS_MASTER_KEY` | generated | 64 hex characters; encrypts secrets |
| `PAAS_OPEN_REGISTRATION` | off | Let anyone register an account |
| `PAAS_MAX_UPLOAD_MB` | `512` | Largest release archive |
| `PAAS_KEEP_RELEASES` | `10` | Releases kept per app for rollback |

Agent settings are in [agent.toml.example](agent.toml.example).

## Limits to know about

- The one-command installer supports Linux servers with systemd. On Windows
  and macOS the agent runs when started by hand, without the proxy setup.
- On Windows, apps are stopped immediately rather than asked to shut down
  first.
- Apps restart when the agent restarts, including on upgrades.
- One process per app: there is no scaling across servers or zero-downtime
  switch between releases yet.

## Building from source

```sh
cargo build --release
cargo test --workspace     # the end-to-end test needs Node.js
```

The binaries are `target/release/paas`, `paasd` and `paas-agent`.
