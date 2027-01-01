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
- **Databases.** A project that uses PostgreSQL, MySQL, MongoDB or Redis
  gets a database on the server, backed up every day and before every migration, with
  `merkeb db backup`, `restore` and `download` when you need them. Backups
  can be copied to storage outside the server.
- **Front end and API together.** A project with several services deploys
  from its root, and the `localhost` addresses the services use to find
  each other are replaced with the real ones.
- **Secrets** encrypted on the server and out of your repository. What a
  local `.env` holds is offered for import and the file is never uploaded.
- **Deploys that do not take the app down.** The running release keeps
  serving until the new one answers. A build that fails changes nothing.
- **Crash recovery and health checks**: apps are restarted with a growing
  delay, restarted when they stop answering, and come back by themselves
  after a reboot, also when the control server is not there.
- **Apps kept apart.** Each app runs as a system user of its own, in its
  own systemd unit, and can read neither another app's files nor merkeb's.
- **Rollback** to any recent release in seconds, without uploading anything.
- **A way back** when the server is lost: one sealed file, or a copy in
  your own storage, brings the whole installation back on a new machine.
- **Logs** streamed to your terminal with `merkeb logs -f`.
- **Memory and processor use** of each app, kept for a week:
  `merkeb metrics`, and drawn in the dashboard.
- **Alerts** in Slack, Discord, Microsoft Teams, Telegram, ntfy, by email or at any webhook
  when an app goes down, a release does not start, or a server goes
  offline, and again when it is back: `merkeb alerts add`.
- **Scheduled jobs**: commands of the app run on a cron schedule, on its
  server and with its environment, from a few lines in `merkeb.toml`.
  `merkeb jobs` shows how each run ended, and an alert says when one
  failed.
- **Static sites** served straight from the build output.
- **Several servers and several users**. Each user sees only their own
  apps and databases, deploys only to the servers they were let onto, and
  what everyone did is in `merkeb audit`.

Apps run directly on the server as ordinary processes: no Docker, no Git
server, no SSH session. Anything that starts with a command works. A
project that comes with a [Dockerfile](#dockerfiles) can be built from
it and run as a container instead, which is how the languages merkeb
does not install are deployed.

## Quick start

You need a Linux server with systemd that you can reach over SSH as root (or
as a user with passwordless sudo). A machine with 1 GB of memory is enough
to start.

Ports 80, 443 and 8443 have to be reachable. A firewall that runs on the
server itself (ufw, firewalld, iptables) is opened by the setup. The
firewall of a hosting provider (a security group, a network rule) is
outside the server and has to be opened by you: the setup tries the ports
from your computer when it is done, and says which ones it could not reach.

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
minutes and is done once per server. Running it again on the same server
repairs the installation and keeps its accounts, apps and data: give it
the administrator you chose the first time.

- A server with less than 2 GB of memory also gets 2 GB of swap space, so
  builds are not killed for lack of memory (`--no-swap` skips this).
- `--email you@example.com` is given to the certificate authorities. With
  it, a second authority steps in when Let's Encrypt refuses a certificate.
- A server that only has an IPv6 address works too.
- [What the setup puts on the server](#files-on-a-server) is listed below,
  and `merkeb server uninstall` takes it off again.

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
- creates a PostgreSQL, MySQL, MongoDB or Redis [database](#databases)
  if the project uses one;
- offers to store what [`.env`](#env-files) holds as encrypted secrets;
- builds the project, runs its migrations and starts it;
- prints its address, for example
  `https://my-project.203.0.113.10.sslip.io`, and opens it the way a
  visitor would to see that it answers. It needs no DNS setup and has a
  real certificate, usually within a minute. When the certificate is
  refused, the reason is in the app's log.

Later deploys are the same command. A deploy of a project in which nothing
changed makes no new release (`--force` makes one anyway). `merkeb init`
writes `merkeb.toml` without deploying, if you want to look first.

merkeb does not guess. A project in a language it cannot install (Ruby,
PHP, Java, .NET, Elixir and others), or one it does not recognise, is
built from its [Dockerfile](#dockerfiles) when it has one, and refused
otherwise, with what to write in `merkeb.toml` to deploy it all the same.

**Use your own domain**

Point the domain's DNS at the server, then:

```sh
merkeb domain add shop.example.com
```

`https://shop.example.com` works as soon as the certificate is issued,
usually within a minute. An account that is not an administrator can only
add a domain whose DNS already leads to the app's server, and an app can
have 100 domains.

## Commands

| Command | What it does |
| --- | --- |
| `merkeb setup user@host` | Install merkeb on your first server and log in. With `--restore`: [bring a lost server back](#losing-the-server) |
| `merkeb init` | Create `merkeb.toml` for the project in this directory |
| `merkeb deploy` | Upload this project, build it and run it. At the root of a project with several services: all of them. `--force`, `--no-domain`, `--no-database`, `--import-env`, `--no-import-env`, `--new`, `--no-wait`, `--preview name` |
| `merkeb github [--branch name] [--previews]` / `--remove` | [Deploy on every push](#deploying-on-every-push) to GitHub, and [a preview of every pull request](#previews-of-pull-requests) |
| `merkeb gitlab [--branch name] [--previews]` / `--remove`, `merkeb bitbucket …` | The same [from GitLab or Bitbucket](#from-gitlab-or-bitbucket) |
| `merkeb preview list` / `delete name` | [Previews](#previews-of-pull-requests) of this project |
| `merkeb dashboard [--port n] [--no-open]` | [The dashboard](#the-dashboard): everything in your browser |
| `merkeb status` | Status, health, release and URLs of this app |
| `merkeb apps` | All your apps |
| `merkeb logs [-f] [-n 200]` | Show output; `-f` keeps following |
| `merkeb jobs` / `run name` / `runs name` | The app's scheduled jobs: when each runs next and how it last ended, run one now, the history of one |
| `merkeb metrics [--hours 24]` | Memory and processor use over the last hour, or up to the week that is kept |
| `merkeb restart` / `stop` / `start` | Control the app without uploading |
| `merkeb releases` | Releases kept on the server |
| `merkeb rollback [version]` | Go back to the previous (or a given) release |
| `merkeb env set KEY=VALUE` / `list` / `remove` | Plain settings, stored in `merkeb.toml` |
| `merkeb secret set NAME[=VALUE]` / `list` / `remove` | Encrypted settings, stored on the server |
| `merkeb registry login HOST` / `list` / `logout HOST` | Logins at the registries an app's private images come from |
| `merkeb domain add name` / `list` / `remove` | Domains served over HTTPS |
| `merkeb db create` / `list` / `backup` / `restore` / … | [Databases](#databases) on the server |
| `merkeb delete` | Stop the app and delete it |
| `merkeb server add name user@host` | Add another server |
| `merkeb server list` / `remove` / `upgrade user@host` | Manage servers |
| `merkeb server grant server user` / `revoke` | Let an account deploy to a server, or stop letting it |
| `merkeb server backup [file]` | Download the server's own data as one sealed file |
| `merkeb server uninstall user@host` | [Take merkeb off a machine](#removing-merkeb-from-a-server) |
| `merkeb server reset-password user@host name` | The way back in when the administrator's password is lost |
| `merkeb offsite set` / `status` / `key` / `remove` | [Copies of backups outside the server](#backups-outside-the-server) |
| `merkeb user add -u name` / `list` / `password` / `remove` | Accounts (administrators only) |
| `merkeb team create name` / `list` / `show` / `add team user [--role r]` / `remove` / `delete` / `share team` / `unshare` | [Teams](#teams): work on the same apps with other accounts |
| `merkeb audit [-n 50] [--user name]` | Who did what (administrators only) |
| `merkeb login` / `logout` / `whoami` / `password` | Your session and your password |
| `merkeb alerts` / `add [address]` / `test [name]` / `remove name` | Where you are told when an app or a server goes down |
| `merkeb token create name` / `list` / `remove` | Access tokens for scripts and CI, given as `MERKEB_TOKEN` |
| `merkeb version` / `upgrade` | Show versions; update the CLI |

Every command has `--help`.

## merkeb.toml

The first deploy (or `merkeb init`) writes this file by looking at your
project. Edit it freely.

```toml
name = "shop"
runtime = "node@22"            # optional: installed on the server for you
install = "npm ci"             # optional: skipped when the dependencies did not change
build = "npm run build"        # optional: runs once per release
release = "npx prisma migrate deploy"   # optional: runs once per release, after the build
command = "npm start"          # how to start the app
port = 3000                    # optional: only for apps that listen on a fixed port
health_path = "/healthz"       # optional: must answer 2xx when the app is healthy
start_timeout = 120            # optional: seconds a new release gets to start listening
stop_timeout = 10              # optional: seconds between SIGTERM and SIGKILL
memory = 512                   # optional: most memory the app may use, in megabytes
persist = ["uploads", "data.db"]   # optional: files kept from one release to the next
worker = true                  # optional: a background worker with no port and no address
also_on = ["second"]           # optional: other servers the app runs on as well

[env]
NODE_ENV = "production"

[jobs.cleanup]                 # optional: a command run on a schedule
schedule = "0 3 * * *"         # every day at 03:00 UTC
command = "node cleanup.js"
```

A setting merkeb does not know is reported, with the one that was probably
meant, and comments in the file are kept when merkeb writes to it.

The app is started with `PORT` set to the port it must listen on, plus
everything in `[env]` and every secret. Secrets win when a name appears in
both. Without `port`, the server picks a free port for the app and keeps it
across deploys, so several apps on one server never collide.

**Deploys.** The new release is built and started next to the running one,
which keeps serving until the new one answers; then requests move over and
the old one is stopped. When the build, the release command or the start
fails, the old release was never touched. Only an app with a fixed `port`
is stopped first, because two releases cannot listen on one port.

**Files an app writes.** Every release runs in a fresh directory, so files
written next to the code are gone after the next deploy. What is named in
`persist` is kept: it lives in the app's data directory on the server and
is put in place in every release. The app also finds that directory in
`MERKEB_DATA_DIR`. A SQLite file that Prisma is set up with is added to
`persist` by `merkeb init`.

**The release command** runs once for a release: a rollback to it, or a
restart, does not run it again. When the app has a database, a copy of it
is made first (see [Backups](#databases)).

A site that is only files once built has `static` instead of `command`:

```toml
name = "docs"
runtime = "node@22"
build = "npm ci && npm run build"
static = "dist"                # serve this directory; "." for the project itself
```

Unknown paths get `index.html`, as single-page apps need, or `404.html`
when the site has one. Dotfiles, `merkeb.toml`, keys and certificates
(`*.pem`, `*.key`, `id_rsa`), database dumps and files (`*.sql`, `*.db`),
logs and `node_modules` are never served. The files are served by Caddy;
on a server set up with `--no-proxy` the agent downloads its own copy.

`id` and `server` are added to `merkeb.toml` on the first deploy so later
deploys update the same app. When the file names an app this login cannot
see (the project came from somebody else, or the server was replaced),
`merkeb deploy --new` creates it here.

### What is uploaded

Everything in the project directory, except:

- what `.gitignore` and `.merkebignore` list;
- `.git`, `node_modules`, `__pycache__`, virtual environments, and a
  `target` directory that Cargo made;
- the build output (`dist`, `build`, `.next` and the like) when the app has
  a build step, since the server builds it again;
- every `.env` file that holds values ([see below](#env-files));
- personal keys such as `id_rsa`. A line `!id_rsa` in `.merkebignore`
  uploads one all the same.

The deploy names what it kept back, and files that look like they hold
secrets and were uploaded (a `server.key`, a service-account file), so that
neither comes as a surprise. Empty directories and symbolic links are
kept, a link that leads out of the project is uploaded as the file it
leads to, and scripts saved with Windows line endings get Unix ones in the
uploaded copy. The archive is checked against the server's size limit
(512 MB unless changed) before anything is sent.

### .env files

A `.env` file holds the settings of the computer it is on, so it is never
uploaded. At every deploy, merkeb reads `.env`, `.env.local`,
`.env.production` and `.env.production.local` and offers to store what the server does not have yet as
encrypted secrets:

- example values such as `your-api-key` are left out;
- a placeholder `JWT_SECRET` or `SESSION_SECRET` is replaced by a generated
  one, the same in every service of a project that shares it;
- what switches the app to development (`NODE_ENV=development`) and what
  points at this computer (a `localhost` address) is left out, and the
  deploy says so;
- names you said no to are not asked about again.

`--import-env` stores them without asking, `--no-import-env` leaves the
files alone, and without a terminal (in CI) nothing is stored unless
`--import-env` is given.

### Scheduled jobs

```toml
[jobs.cleanup]
schedule = "0 3 * * *"          # every day at 03:00 UTC
command = "node scripts/cleanup.js"

[jobs.reminders]
schedule = "*/15 9-17 * * mon-fri"
command = "python manage.py send_reminders"
timeout = 600                   # optional: seconds a run may take; an hour when left out
timezone = "Europe/Berlin"      # optional: the clock this job's schedule is read on
```

A job is a command that the app's server runs when its time comes. It
runs in the release that is serving, as the app's own user, with the
app's environment (`[env]`, the secrets, `DATABASE_URL`) and
`MERKEB_JOB` set to its name, so it can do what the app can: clean up
rows, send mail, build a report. What it writes goes to the app's log.
Jobs take effect with the next `merkeb deploy`.

The schedule is the five fields of cron: minute, hour, day of the
month, month, day of the week. It is read in UTC unless a time zone is
named: `timezone = "Africa/Addis_Ababa"` at the top of `merkeb.toml`
for all the jobs of the app, or in a job for that one. Where clocks are
put forward and back, a job of a certain hour still runs once a day: at
the first of two times that come twice, and right after an hour that is
skipped. A job of every hour runs by the time that passes. Each is `*`, a number, a range `1-5`, a
list `0,30`, or any of those with a step `*/15`; months and weekdays may
be named. `@hourly`, `@daily`, `@weekly`, `@monthly` and `@yearly` work
too. A schedule that means nothing is refused when you deploy, with the
reason.

```console
$ merkeb jobs
  NAME       SCHEDULE (UTC)         NEXT RUN (UTC)    LAST RUN (UTC)    RESULT
  cleanup    0 3 * * *              2026-03-02 03:00  2026-03-01 03:00  finished in 7 s
  reminders  */15 9-17 * * mon-fri  2026-03-02 09:00  2026-02-27 17:45  failed: exit code 1

$ merkeb jobs run cleanup
  Running the job 'cleanup' of shop on its server…
✔ The job 'cleanup' finished in 6 s.

$ merkeb jobs runs reminders
  STARTED (UTC)        RELEASE  HOW        RESULT
  2026-02-27 17:45:00  v12      on time    failed: exit code 1
  2026-02-27 17:30:00  v12      on time    finished in 2 s
```

- A run that ends with an error, runs out of time or could not be started
  is on record as failed, and is told where your [alerts](#alerts) go.
  `merkeb jobs run` ends with an error then too, so a script can rely on
  it.
- A job does not run twice at once: when its time comes while the run
  before is still going, that run is left alone and the new one is on
  record as not started.
- Jobs run while the app runs. A stopped app's jobs wait, and a time that
  passed meanwhile is not made up for.
- The server keeps the time itself, so jobs run when the control server
  cannot be reached, and their runs are on record once it is back. A run
  that was going when the server's agent was restarted (an upgrade, a
  reboot) is ended and on record as stopped.
- The last 100 runs of each job are kept.

### What an app uses

```console
$ merkeb metrics
shop-api, the last hour: 60 readings

  Memory  latest 212 MB   average 208 MB   highest 240 MB
          ▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇█▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇▇

  CPU     latest 2.4%   average 3.1%   highest 61.0%
          ▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁█▂▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁
```

The server reads each app's memory and processor time every 20 seconds or
so from the count the Linux kernel keeps for it, and keeps the highest
reading of each minute for a week. `--hours 24` shows a day, `--hours 168`
the week. CPU is the share of one processor: 200% is two kept busy. Where
the app was not running the chart is empty. The dashboard draws the same
readings. An app on a server whose agent was started by hand has none.

### Alerts

```console
$ merkeb alerts add
Address of the webhook (not shown):
✔ Alert 'discord' added: a test message arrived at discord.com (discord).
```

Give it the address of a webhook, and you are told there when

- an app is **down**: it stopped and could not be started again, five
  times in a row;
- a **release did not start**, and the one before keeps answering;
- an app **stopped by itself and was started again** (at most once an
  hour for each app);
- it is **running again**;
- a run of a **scheduled job failed**;
- a **server goes offline**, and when it is back.

The kind of address is told from the address itself:

| Address | What is sent |
|---|---|
| Slack incoming webhook (`hooks.slack.com/…`) | `{"text": …}` |
| Discord webhook (`discord.com/api/webhooks/…`) | `{"content": …}` |
| Microsoft Teams webhook (`….webhook.office.com/…`, or a workflow's at `….logic.azure.com/…` or `….api.powerplatform.com/…`) | a card with the text |
| Telegram: `https://api.telegram.org/bot<token>/sendMessage?chat_id=<chat>` | the text, to that chat |
| An ntfy topic (`https://ntfy.sh/<topic>`) | the text |
| Anything else | JSON: `event`, `app`, `server`, `text`, `at` |

`--format slack` (or `discord`, `teams`, `telegram`, `ntfy`, `json`) says
it for an address that does not tell, such as your own ntfy or Mattermost.
The `event` is one of `app_down`, `release_failed`, `app_restarted`,
`app_recovered`, `job_failed`, `server_offline`, `server_online` and
`test`.

By email, name who it is for and the mail server that sends it, as your
mail provider gives them:

```sh
merkeb alerts add --email you@example.com --smtp smtp.example.com --smtp-user you@example.com
```

The password of the mail account is asked for without being shown (or
read from `MERKEB_SMTP_PASSWORD`), and kept sealed with the rest.
`--email` may be given several times, and `--from` names the sender when
it is not the one that logs in. The mail server is spoken to on port 465,
encrypted from the first byte; name another port (`smtp.example.com:587`)
and the conversation turns encrypted before anything is said. A mail
server that offers no encryption is used only when it is on the server
itself or its network, which an administrator alone may name.

A test message is sent first, and the alert is added only when it arrived.
Whoever has the address can post there, so it is asked for without being
shown (or read from `MERKEB_ALERT_URL`), kept sealed on the server, and
never shown again: `merkeb alerts` lists the host only, and when a message
last arrived. A message that is refused is tried again for about an hour.

You are told about your own apps and the servers they run on. An
administrator is also told about every server, and with `--all` about
everybody's apps. The address has to be `https://` and outside the server
and its network, unless an administrator adds it. An app that was stopped
with `merkeb stop` is not down, and nothing is said about it.

### The dashboard

`merkeb dashboard` opens your apps, databases and servers in the browser:

```console
$ merkeb dashboard
✔ The dashboard of https://203.0.113.10:8443 is at http://127.0.0.1:4770
→ It is open in your browser. To open it again:
  http://127.0.0.1:4770/#key=…
  It answers only this computer, and stops when you press Ctrl+C.
```

- **Apps**: status, release, address and server of each; its output as it
  is written; its memory and processor use over the last hour, day or
  week; restart, stop, start and delete; its releases, and going back to
  one; its scheduled jobs, how their runs ended, and running one now;
  its domains and secrets.
- **Databases**: status, the apps that use each, its backups; back up now,
  put a backup back, delete.
- **Servers**: which are online, what they run, when they were last heard.
- **Alerts**: where you are told when something goes down; add one, send
  a test, remove it.
- **Activity** (administrators): who did what.

What cannot be undone asks for the name to be typed first. Deploying stays
with `merkeb deploy` and with [pushes](#deploying-on-every-push): it
uploads a directory, which a page cannot do.

The page is served by the `merkeb` program on your own computer, for as
long as the command runs, and talks to the server through it with the
login the CLI has. So there is nothing to log in to, and the server gets
no web page and no new port:

- it answers only requests from this computer (`127.0.0.1`);
- the address it prints holds a key, made anew on every run, without
  which it shows nothing. The browser keeps the key for that tab only and
  takes it out of the address;
- a page of another site open in the same browser cannot use it: requests
  without the key, from another site, or under another name for this
  computer are refused;
- secret values and database addresses are never sent to the page.

`--port` picks the port (4770 unless taken) and `--no-open` prints the
address without opening a browser.

### Deploying on every push

`merkeb github`, run once in a project that is on GitHub and has been
deployed, makes every push deploy it:

```console
$ merkeb github
✔ Wrote .github/workflows/merkeb.yml
✔ Created the access token 'github-shop' and stored it as the secret MERKEB_TOKEN of ada/shop

→ Every push to 'main' deploys once this is committed and pushed:
    .github/workflows/merkeb.yml
    merkeb.toml
```

- The workflow is for GitHub Actions: on each push to the repository's
  main branch (`--branch name` for another) a machine of GitHub's checks
  the code out, installs merkeb and runs `merkeb deploy`. The server is
  never given the repository, and nothing on it waits for GitHub.
- The access token is stored as the repository secret `MERKEB_TOKEN` by
  the GitHub CLI (`gh`) when that is installed and logged in. Without it
  the token is shown once, with the page to add it on.
- `merkeb.toml` has to be in the repository: it says which app a
  directory is. That is why the project is deployed once by hand first.
- A push that changes nothing of the app deploys nothing. A deploy that
  fails is a failed run on the repository's Actions page, with merkeb's
  output in it, and the release from before keeps running.
- Secrets and what was taken from `.env` files stay on the server from
  earlier deploys. GitHub is given none of them.
- The workflow holds the server's address and, for a server with its own
  certificate, that certificate. Neither is a secret, but in a public
  repository anyone can read them.
- The token can do what your account can. `merkeb github --remove` takes
  it back, with the workflow and the secret.

#### From GitLab or Bitbucket

The same for a repository kept elsewhere, from the project's directory:

```sh
merkeb gitlab      # gitlab.com, or a GitLab of your own
merkeb bitbucket   # bitbucket.org
```

- **GitLab**: the job is written to `.gitlab/merkeb.yml`, and
  `.gitlab-ci.yml` is made to include it (it is created when there is
  none). It runs on pushes to the branch and on pipelines started for it
  by hand, one deploy at a time, in the `deploy` stage, or in the last
  stage your pipeline names when it names its own. The token is stored
  as the masked CI/CD variable `MERKEB_TOKEN` by the GitLab CLI (`glab`)
  when that is installed and logged in; without it the token is shown
  once, with the page to add it on. Leave the variable unprotected unless
  the branch is a protected one.
- **Bitbucket**: the step is added to `bitbucket-pipelines.yml` as the
  last of what runs on a push to the branch, between two `# merkeb:`
  comments (the file is created when there is none). Bitbucket has no
  command-line tool to store a variable with, so the token is always
  shown once: add it as the repository variable `MERKEB_TOKEN`, with
  **Secured** ticked.
- A pipeline file of yours is only ever added to, and only where that
  changes nothing else: taken out again with `--remove`, the file is to
  the letter what it was. Where the deploy cannot be added that way, the
  file is left alone and you are shown the lines to add yourself. On
  Bitbucket that is the case when a `default` pipeline or a pattern such
  as `'**'` runs for the branch now, since an entry for the branch would
  take it away from them.
- `--branch name` and `--remove` work as with `merkeb github`, and
  `merkeb gitlab --previews` makes
  [a preview of every merge request](#previews-of-pull-requests). From a
  Bitbucket pipeline of your own, `merkeb deploy --preview <name>` and
  `merkeb preview delete <name> --yes` do the same.

### Previews of pull requests

`merkeb github --previews` also writes a second workflow: every pull
request is deployed as a **preview**, the project a second time beside
the apps it runs as, and a comment under the pull request says where it
is. Each push to the pull request updates it, and closing or merging the
pull request deletes it.

```console
$ merkeb github --previews
✔ Wrote .github/workflows/merkeb.yml
✔ Wrote .github/workflows/merkeb-preview.yml
```

A preview of `shop` for pull request 12 is an app called `shop-pr-12`:

- on the same server, with an address of its own
  (`shop-pr-12.<server ip>.sslip.io`) and a port the server picks. An app
  that listens on a fixed port whatever `PORT` says cannot have a preview
  beside it;
- with the secrets `shop` has at the moment the preview is made. They are
  the preview's own from then on, so a pull request can be tried with
  another value (`merkeb secret set` does not reach previews);
- with databases of its own, of the kinds `merkeb.toml` asks for, which
  start empty and are filled by the release command. The app's data is
  never the preview's;
- without the app's scheduled jobs, and without alerts when it is down;
- in a project of several services, one preview of each, wired to each
  other and not to the apps.

A pull request from a fork is not deployed: it is somebody else's code,
and GitHub gives its runs no secrets.

**On GitLab**, `merkeb gitlab --previews` adds two jobs to
`.gitlab/merkeb.yml`. One runs in the pipeline of every merge request
from a branch of the project and deploys its preview, `shop-mr-12` for
merge request 12; GitLab shows its address on the merge request, as the
environment `merkeb-preview/mr-12`. The other deletes the preview: GitLab
runs it when the merge request is merged or closed, and it can be run by
hand. A merge request from a fork is not deployed. Two things are
GitLab's own way and worth knowing:

- the variable `MERKEB_TOKEN` must not be *protected*, since the
  pipelines of merge requests are not;
- once a project has a job for merge requests, GitLab shows the merge
  request's own pipeline on it. Jobs of yours without `rules` are not in
  that pipeline; give the ones that should be a rule for
  `$CI_PIPELINE_SOURCE == "merge_request_event"`. A `workflow` of yours
  that lets no merge request through keeps previews from being made, and
  `merkeb gitlab --previews` says so.

Without GitHub the same is done by hand, from the project's directory:

```sh
merkeb deploy --preview try-new-checkout   # merkeb.toml is left as it is
merkeb preview list
merkeb preview delete try-new-checkout     # its apps, and the databases made for it
```

A preview is named with up to 20 lowercase letters, digits and `-`, and an
app can have 30 at a time. Deleting an app deletes its previews.

### Teams

An account sees its own apps and databases, and nobody else's. A **team**
is how several accounts work on the same ones:

```sh
merkeb team create core               # you are its first owner
merkeb team add core bob              # as a developer
merkeb team add core eve --role viewer
merkeb team share core                # in a project's directory: its apps go in
```

| In the team | Can |
| --- | --- |
| viewer | see the team's apps, their status, logs, metrics, releases, jobs, domains, the names of their secrets, and the databases with their list of backups |
| developer | also deploy, start, stop, restart, roll back, run jobs, set secrets and domains, make previews, read a database's address, back it up, download a backup and restore one |
| owner | also delete apps, databases and backups, take an app out of the team, and say who is in the team and as what |

- An app is put into a team by the account it belongs to (`merkeb team
  share`), and stays that account's: its owner can do everything with it
  whatever they are in the team. The databases it uses that are its
  owner's go with it, and so do its previews. `merkeb team unshare` takes
  it out again.
- The others work from their own copy of the project: `merkeb.toml` says
  which app a directory is, so `merkeb deploy`, `merkeb logs` and the
  rest work for them as they do for the owner. An app keeps its one
  address and its one set of secrets, whoever deploys it.
- When an app of a team goes down, every member with an
  [alert](#alerts) is told, not only its owner.
- `merkeb team add` with another `--role` changes what a member is.
  `merkeb team remove core bob` takes somebody out (your own name leaves
  the team), and what was theirs leaves with them. A team always has an
  owner. `merkeb team delete` leaves the apps running, as their owners'
  alone.
- `merkeb team list` shows your teams, and `merkeb team show core` its
  members, apps and databases. A team is unknown to anyone who is not in
  it, the administrator included, and being in a team gives no access to
  a server: making a new app still takes `merkeb server grant`.

### One app on several servers

An app runs on one server unless `merkeb.toml` names more:

```toml
also_on = ["second", "third"]   # servers added with `merkeb server add`
```

The next `merkeb deploy` starts the app on them too, and taking a name
out stops it there.

- The server the app was first deployed to stays its **first**. Every
  server of the app answers for the app's domains, and shares the
  requests out in turn between itself and the others. A server that
  does not answer is passed over at once and tried again a little later,
  so a server that goes away costs no requests.
- **Give a domain a DNS record for each server** and the app goes on
  answering while any of them is up, the first one included:

  ```
  $ merkeb domain add shop.example.com
  This app runs on 2 servers, and each of them answers for shop.example.com. With a DNS record for each, it goes on working while any of them is up:
    main    203.0.113.10
    second  203.0.113.20
  $ merkeb domain list
    https://shop.example.com  leads to main only: a DNS record with 203.0.113.20 for second keeps it working when main is down
  ```

  A browser that gets no answer at one address of a name tries the
  next. A domain with one record, and the automatic address, which is
  the first server's by its name, are down when that server is.
- Each server fetches a certificate of its own for the domain. The
  certificate authority checks a name at whichever server the DNS hands
  it, so a server passes a check that is not its own on to the others,
  over port 80, which they have open for this anyway.
- With the first server down, what is only there is down too: a
  [database](#databases) merkeb made for the app, a service
  [mounted](#projects-with-several-services) under the app's address
  that does not name the other servers in its own `also_on`, the jobs
  and previews. When your control server is on that machine, nothing
  can be deployed until it is back; the apps on the other servers go on
  as they are, also over a restart.
- The servers ask each other on port 443, which they have open anyway.
  Each proves itself to the other with a certificate signed by your
  control server, so an instance answers the app's servers and nobody
  else. The app is asked under its own address, and `X-Forwarded-For`
  begins with whoever asked first.
- A release goes to the first server alone. Once it runs there, the
  others fetch it, build it and start it, each beside the one that
  answers until the new one does. One that fails on the first server
  never reaches the others. `merkeb deploy` waits for every server and
  says how each did; `merkeb rollback`, `restart`, `stop` and `start`
  reach them all.
- `merkeb status` shows the app on each server, `merkeb logs` says which
  server a line is from, and `merkeb metrics` counts what they use
  together. An [alert](#alerts) names the server the app went down on.
- The release command and the [scheduled jobs](#scheduled-jobs) run on
  the first server only, so a migration runs once.
- What an app keeps in `persist` is kept on each server by itself, and
  not copied between them: keep what must be shared in a database or in
  object storage.
- A [database](#databases) of the app stays on the first server, with
  its backups, and the app uses it from every server. On the others the
  app finds it on a port of `127.0.0.1` that leads to the first server,
  again over port 443 and with the servers' certificates, and only for
  the servers the app runs on. `DATABASE_URL` and the other variables
  say the right port on each server, so the app needs no change. What
  is said there travels to the first server and back, so a query from
  another server takes that much longer.
- The open connections to the database stay open when the first
  server's proxy takes a new configuration, at a deploy of any app
  there. Only a Caddy of your own from before 2.7, which merkeb leaves
  as it is, ends them; the app then connects again.
- Previews run on the first server.

### Projects with several services

A project with a front end and an API in sibling directories deploys from its
root with the same `merkeb deploy`. Each directory that holds an app becomes
a service with its own `merkeb.toml`, and the root gets one that names them:

```toml
name = "shop"
services = ["backend", "frontend"]
```

A root that is an app itself, with services in directories below it, has
its own `command` next to `services`; the others know it as `root`.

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
service; `${ws_url}` and `${backend.ws_url}` are the same for WebSockets
(`wss://…`). Serving the API under a path of the front end's address keeps
the browser on one origin, so nothing cross-origin has to be configured.
When the front end has routes of its own under that path, it gets
`${backend.url}` instead. A backend whose own routes do not begin with the
path is mounted as `"/api" = { service = "backend", strip = true }`, which
passes `/api/users` on as `/users`.

When one service fails to deploy, the others are still deployed, and the
end of the output says which are live and which are not and why. The
command then exits with an error, so a script notices. A project wired by
addresses cannot be created with `--no-domain`; the deploy says so before
it creates anything. An address written straight into the code, with no environment
variable, cannot be changed from outside: merkeb points it out when it
matters.

Other commands (`logs`, `secret`, `rollback` and so on) work inside a
service's directory, on that service.

### Databases

An app that uses PostgreSQL, MySQL, MongoDB or Redis gets a database on
its own server:

```toml
database = "postgres"              # or "mysql", "mongodb", "redis"
# database = ["postgres", "redis"]  # one of each kind named
```

The first `merkeb deploy` writes that line when it sees PostgreSQL in the
project (a Prisma schema, the `pg`, `psycopg` or `asyncpg` packages, a
`postgres://` address in `.env`, and so on) and no address of a database
hosted elsewhere. It then creates the database, named after the app, and
gives the app its address in `DATABASE_URL`, and under the other names
apps read it from: `POSTGRES_URL`, `PGHOST`/`PGUSER`/`PGPASSWORD`/
`PGDATABASE`, `DB_HOST`/`DB_USER`/`DB_PASSWORD`/`DB_NAME`, the `POSTGRES_*`
and the `DATABASE_*` ones. PostgreSQL itself is installed on the server the
first time a database is needed. Pass `--no-database` to skip all of this.

**MySQL.** `database = "mysql"` works the same way, and the first deploy
writes it when it sees MySQL in the project: the `mysql2`, `mysqlclient` or
`PyMySQL` packages, a Prisma schema with `provider = "mysql"`, a
`mysql://` address in `.env`, or Laravel's `DB_CONNECTION=mysql`. MySQL
databases are served by MariaDB, which speaks MySQL's protocol and is what
the server's own packages provide; it is installed the first time one is
needed and listens on the server only. The app finds its database in
`DATABASE_URL` and `MYSQL_URL` (`mysql://…`), and in `MYSQL_HOST`/
`MYSQL_PORT`/`MYSQL_USER`/`MYSQL_PASSWORD`/`MYSQL_DATABASE`, the `MYSQL…`
names without the underscore, and `DB_HOST`/`DB_PORT`/`DB_DATABASE`/
`DB_USERNAME`/`DB_PASSWORD`. A server that already runs Oracle's MySQL is
left as it is and the database is refused: the two cannot be installed
side by side.

**MongoDB.** `database = "mongodb"` gives the app a MongoDB database, and
the first deploy writes it when it sees MongoDB in the project: `mongoose`
or the `mongodb` driver, `pymongo` or `motor`, the Go and Rust drivers,
Mongoid, a Prisma schema with `provider = "mongodb"`, or a `mongodb://`
address on your own machine in `.env`. The system's packages no longer
carry MongoDB, so merkeb brings its own: the server, `mongodump`,
`mongorestore` and `mongosh` from MongoDB's downloads, each checked against
a checksum that is part of merkeb, kept under
`/usr/local/lib/merkeb/mongodb` and run as a service and a user of their
own. It listens on the server only, lets nobody in without a password, and
runs as a replica set of one member, so transactions and change streams
work. The app finds its database in `MONGODB_URI` and `DATABASE_URL`
(`mongodb://…`), in `MONGO_URL` and `MONGO_URI`, and in `MONGODB_HOST`/
`MONGODB_PORT`/`MONGODB_USER`/`MONGODB_PASSWORD`/`MONGODB_DATABASE`. Its
user reads and writes that one database and nothing else. A MongoDB of
your own on the server is left alone: merkeb's takes another port.
MongoDB needs a processor with AVX (any Intel or AMD server of the last
ten years) or ARMv8.2; on an older one the database is refused and says so.

**Redis.** `database = "redis"` gives the app a Redis of its own, and the
first deploy writes it when it sees Redis in the project: the `redis`,
`ioredis` or `bullmq` packages, `redis` or `django-redis` in Python,
`go-redis`, Sidekiq, Predis, or a `redis://` address on your own machine
in `.env`. Redis has no separate databases with users of their own, so
each one here is its own server: its own process, port, password and
files, run as a system user of its own that can write nowhere else. It
listens on the server only and answers nobody without the password. The
app finds it in `REDIS_URL` (`redis://default:<password>@127.0.0.1:<port>`)
and in `REDIS_HOST`, `REDIS_PORT` and `REDIS_PASSWORD`; `DATABASE_URL` is
never Redis, so an app can have one beside any other database:
`database = ["postgres", "redis"]`. It is named after the app with
`_redis` at the end.

What is written to it is kept: every write is on disk within a second, and
a Redis that is killed, or a server that restarts, comes back with its
data. It is backed up like the others. Where the server's system has
Valkey in the place of Redis in its packages (Fedora, AlmaLinux 10, Arch),
Valkey is what runs: it speaks the same protocol and keeps the same files.

An app with several kinds has one of each, and all are copied before a
release command runs. `DATABASE_URL` and the names that
belong to no kind (`DB_HOST` and the like) then speak of the PostgreSQL
one; the MySQL one is under the `MYSQL…` names. Commands that take a
database's name need it then: `merkeb db backup shop_mysql`. A database is
named after its app, a MySQL one with `_mysql` at the end, a MongoDB one
with `_mongodb`, a Redis with `_redis`. With several, `DATABASE_URL`
speaks of the first there is of PostgreSQL, MySQL and MongoDB.

A database that cannot be made or dropped says why in `merkeb db list`
instead of staying "creating" for ever.

The database listens on the server only, not on the internet, has its own
user and password, and cannot be opened by the users of other databases.
Deleting an app leaves its database alone; only `merkeb db delete` removes
one.

| Command | What it does |
| --- | --- |
| `merkeb db create [name] [--engine mysql\|mongodb\|redis]` | Create a database. Without a name: the one of the app in this directory. PostgreSQL unless `--engine` says otherwise |
| `merkeb db list` | Your databases, their kind, the apps using them, the last backup |
| `merkeb db backup [--download [file]]` | Back up now, and optionally save the backup on your computer |
| `merkeb db backups` | The backups kept on the server |
| `merkeb db download [backup] [--to file]` | Save the newest (or a given) backup on your computer |
| `merkeb db restore --backup <id>` | Replace the contents with a backup |
| `merkeb db restore --file <dump>` | Replace the contents with a dump from your computer |
| `merkeb db restore --cancel` | Stop a restore that has not replaced anything yet |
| `merkeb db connect [name]` / `disconnect` | Give the app in this directory a database's address, or stop |
| `merkeb db url` | Print the address, password included |
| `merkeb db delete <name>` | Delete a database, its contents and its backups |

Commands that take no name work on the database of the app in the current
directory.

**Backups.** Every database is backed up once a day and the last seven
daily backups are kept. Backups you ask for are kept until the database is
deleted. A copy is also made before each release command (a migration)
runs, and the last five of those are kept: `merkeb db backups` shows which
release each one is from, and `merkeb rollback` reminds you that going
back to older code does not undo a migration, which such a copy does.
Backups are stored by `merkebd` under `/var/lib/merkeb/server/backups` in
`pg_dump`'s archive format, so a downloaded backup can be loaded anywhere
with `pg_restore`. A MySQL backup is gzipped SQL from `mariadb-dump`, with
its views, triggers, routines and events: `gunzip -c file | mysql db`
loads it anywhere. A MongoDB backup is a gzipped archive from
`mongodump`: `mongorestore --gzip --archive=file` loads it anywhere. A
Redis backup is a snapshot (an RDB file), the same file Redis keeps as
`dump.rdb`: any Redis starts from it.

Backups on the server's own disk are lost together with the server. Have
them [copied outside it](#backups-outside-the-server).

**Restores.** A restore is loaded into a new database, and the app is
switched to it only when all of it arrived: a dump that fails halfway
leaves the live database as it was. What the database held before is kept
as a backup, and the command prints how to go back to it. `--file`
takes an archive made by `pg_dump -Fc` or plain SQL, gzipped or not, which
is how you move an existing database in. Statements a dump from elsewhere
contains that do not apply here, such as other owners, are skipped and
reported.

MariaDB cannot put one database in the place of another, so a MySQL
restore works in two steps. The dump is first loaded into a database
beside the real one, by a user that reaches nothing else; a file that does
not load stops there, and nothing was changed. Only then is the real
database emptied and filled, and while that runs the app sees it filling.
Should that fail all the same, what the database held is loaded back. A
MySQL dump is SQL text from `mysqldump` or `mariadb-dump`, gzipped or not.
Views, triggers and routines that a dump from elsewhere says belong to
another user (`DEFINER`) are skipped and reported.

A MongoDB restore works as a MySQL one does, in the same two steps. It
takes an archive made with `mongodump --archive`, gzipped or not, of a
database of any name: its collections and indexes go into this one.

A Redis restore takes a snapshot: a backup made here, or the `dump.rdb`
of another Redis. The file is checked with Redis's own checker, shut off
from the server, before anything is touched; one that is no snapshot, is
broken, or is from a newer Redis than the server's is refused, and nothing
was changed. Then the Redis is stopped, started on the file, and the app
sees the restored data when it connects again. Should it not start on the
file, what it held is put back.

A dump is a program: SQL text can hold lines that run commands on the
machine that loads it. On your server a dump is loaded by a process that is
no user of the server, sees it read-only, and is logged in to the database
server as the database's own user. Whatever a dump holds, it reaches that one
database and nothing else: not the server, not merkeb, not the databases of
other people on it.

### Backups outside the server

An administrator names a bucket at any storage service that speaks the S3
protocol (Amazon S3, Backblaze B2, Cloudflare R2, MinIO and others):

```sh
merkeb offsite set --endpoint https://s3.eu-central-1.amazonaws.com \
    --bucket my-backups --access-key AKIA...
```

The secret key is asked for (or read from `MERKEB_OFFSITE_SECRET_KEY`), so
it stays out of the shell's history. From then on every finished backup is
copied there, together with the release each app is running and the
server's own data: accounts, apps, settings and the keys that seal secrets.
The server's own data is copied soon after something changed, sealed under
a **recovery key** that the command prints once. Keep that key somewhere
that is not the server. `merkeb offsite key` shows it again, `merkeb
offsite status` shows how far the copies are, and a backup that is no
longer on the server is fetched back from the bucket when it is needed.

Without a bucket, `merkeb server backup` downloads the same thing as one
sealed file, with the newest backup of every database inside.

### Losing the server

On a new machine:

```sh
merkeb setup root@203.0.113.20 --restore merkeb-snapshot.mkb     # from the file
merkeb setup root@203.0.113.20 --restore-offsite \
    --endpoint https://s3.eu-central-1.amazonaws.com --bucket my-backups --access-key AKIA...
```

Either asks for the recovery key (or reads `MERKEB_RECOVERY_KEY`) and
brings back the accounts, the apps with their secrets and domains, and
the databases from their newest backups. Automatic addresses follow the
new machine's IP address; your own domains need their DNS pointed at it.

When only the administrator's password is lost, `merkeb server
reset-password root@203.0.113.10 <username>` sets a new one over SSH.

### What merkeb recognises

| Project | Found by | What it does |
| --- | --- | --- |
| Node.js | `package.json` | Installs with npm, pnpm, yarn or bun, whichever the lockfile or `packageManager` says; runs the `build` script; starts with the `start` script |
| Next.js, Nuxt, NestJS, Express, Hono and the like | their package | The same, started with their production server |
| Prisma | `prisma` in `package.json` | `prisma generate` during the build; `prisma migrate deploy` before each start when the project has migrations |
| Vite, Create React App, Angular, Astro, Vue CLI, Gatsby, Docusaurus, Eleventy, Next.js with `output: "export"` | their package and no server of their own | Builds, then serves the output directory as a static site |
| Deno | `deno.json` | Runs the `start` task or the entry file |
| Plain HTML | `index.html` | Serves the directory |
| Django | `manage.py` | `migrate` before each start; gunicorn when it is in the requirements |
| FastAPI, Flask | `FastAPI(` or `Flask(` in the code | uvicorn or gunicorn when present, their own runner otherwise |
| Other Python | `requirements.txt`, `pyproject.toml`, `Pipfile`, `main.py`, `app.py` | A virtual environment, installed with pip, Poetry or uv, whichever the project uses; runs the entry file |
| Go | `go.mod` | `go build`, runs the binary |
| Rust | `Cargo.toml` | `cargo build --release`, runs the binary |

| Anything with a `Dockerfile` that is none of the above | `Dockerfile` | Builds the image and runs it as a [container](#dockerfiles) |

Anything else works too: write `command` (and `build`) yourself, with
`runtime = "system"` for a language you installed on the server yourself.
A port the code listens on without reading `PORT` is found and written to
`merkeb.toml`.

### Dockerfiles

An app can be built from a Dockerfile and run as a container instead:

```toml
name = "billing"
dockerfile = "Dockerfile"      # built on the server, run as a container
release = "bin/migrate"        # optional: run in a container of the image, once per release
port = 8080                    # only when the app listens on a port of its own
memory = 512
persist = ["/app/uploads"]     # directories inside the container that are kept
```

The first deploy writes this for a project merkeb cannot build itself
(Ruby, PHP, Java, .NET, Elixir and anything else) that has a `Dockerfile`:
`port` is what the Dockerfile exposes (`EXPOSE`), and `persist` what it
declares as volumes (`VOLUME`). A project merkeb does build itself stays
without a container even when it has a Dockerfile; put `dockerfile` in
place of `runtime`, `install`, `build` and `command` to use it. With
`command`, that is run (by the image's `/bin/sh`) in place of what the
image starts.

Everything else is as for any app: the address and its certificate,
secrets and `[env]`, databases, scheduled jobs, logs, metrics, alerts,
health checks, rollbacks, and a new release that takes over while the old
one still answers. What to know:

- **The port.** The container shares the server's network. It must listen
  on `$PORT`, or on the port written in `merkeb.toml`, and it reaches its
  databases at `127.0.0.1`, as `DATABASE_URL` says. Nothing is published
  with `-p`.
- **Kept directories.** Each path in `persist` is a volume that outlives
  releases. It starts with what the image has at that path, owned as the
  image has it. Everything else a container writes is gone with it.
- **Images.** A release's image is kept as long as the release is, so a
  rollback does not build again, and removed with it. Layers that did not
  change are not built again. An image named without a registry
  (`FROM node:22`) comes from Docker Hub.
- **Private images.** A Dockerfile that starts from an image not open to
  everybody needs the app logged in at its registry:

  ```
  merkeb registry login ghcr.io --username you
  ```

  asks for the password or access token (or reads it with
  `--password-stdin`, or from `MERKEB_REGISTRY_PASSWORD`), and the next
  `merkeb deploy` fetches from there. It is kept encrypted on the
  control server, per app, handed to the app's servers for a build, and
  never written to their disks or shown again. `merkeb registry list`
  shows where the app is logged in, `merkeb registry logout ghcr.io`
  forgets it. Docker Hub is `docker.io`. A build that a registry turns
  away says which registry it was. A preview starts with the logins its
  app has.
- **What runs it.** [Podman](https://podman.io), from the system's
  packages, installed by the first deploy that needs it. There is no
  Docker service: the container is a process in the app's own systemd
  unit. Images, containers and volumes are in a store of merkeb's own
  (`/var/lib/merkeb/containers`), apart from any containers you run on the
  server yourself with Podman or Docker, which merkeb does not touch.
- **Shut in.** Root inside the container is not root on the server: each
  app's containers run as users from a range of ids that is that app's
  alone, without the right to gain privileges. A container sees none of
  the server's files.

### Addresses

A new app gets `<name>.<server ip>.sslip.io` on its first deploy, when the
server has a public address. [sslip.io](https://sslip.io) is a public DNS
service that answers such a name with the address inside it. A server with
only an IPv6 address gets names with that address in them, its colons
written as dashes. `merkeb deploy --no-domain` skips it, `merkeb domain
remove` takes it away, and `merkeb domain add` with no name gives it (back)
to an app. Your own domains work next to it or instead of it. When a
server's IP address changes, the automatic addresses of its apps change
with it.

Certificates for these addresses come from Let's Encrypt, which issues a
limited number a week for all of sslip.io together, shared with everybody
who uses that service. When it refuses, the reason is written to the
app's log, and with `--email` at setup a second authority is asked. Your
own domain has no such limit.

### Runtimes

`runtime` names the language your app needs and its version. The first
deploy that asks for a version installs it on the server, in merkeb's own
directory, without touching anything else on the machine. Later deploys
reuse it. Versions are installed side by side, so two apps can use
different ones. A version that moves (`node@22`, `rust@stable`, `latest`)
is looked up again once a day, so a deploy gets its current patch release;
an exact one (`node@22.11.0`) stays what it is. Runtimes that no kept
release uses any more are removed.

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

Every app runs in a systemd unit of its own, as a system user of its own
(`mkb-…`). Apps therefore do not depend on the agent: upgrading or
restarting it leaves them running. The agent keeps the last thing it was
told to run, so after a reboot the apps start at once, whether or not the
control server can be reached.

## Security

- The CLI and the agents talk to `merkebd` over TLS. `merkeb setup` has the
  server generate its own certificate, and the CLI and agents accept only
  that exact certificate, so no domain or certificate authority is needed.
  A renewed certificate is picked up without a restart. The CLI warns when
  it is pointed at a server without TLS.
- Passwords are stored as bcrypt hashes. Agent keys and access tokens are
  stored as SHA-256 digests and shown once. Wrong passwords are counted per
  address that tried, and further tries from it are refused for a while.
  Changing a password ends the account's other logins.
- On your computer the login is in `~/.merkeb/credentials.toml`, readable
  by you alone. On Windows the token in it is encrypted with the key
  Windows keeps for your user (DPAPI), so a copy of the file is of no use
  elsewhere.
- Secrets are encrypted with ChaCha20-Poly1305 under a key kept in a separate
  file (`/var/lib/merkeb/server/master_key`). The API never returns them.
  Back that file up together with the database: without it secrets cannot be
  read.
- The first account registered on a server is its administrator. After that,
  registration is closed and the administrator adds accounts with
  `merkeb user add`. An account sees its own apps and databases, and
  those put into a [team](#teams) it is in, as far as what it is in that
  team goes. It deploys new apps only to servers it was let onto
  (`merkeb server grant`).
- Every request that changes something or reads a secret is recorded with
  who made it, from where and how it ended. `merkeb audit` shows the
  record, which is kept for a year.
- Databases accept connections from the server itself only. Each has its
  own user and a generated password, kept encrypted like a secret, and other
  databases' users cannot connect to it. The agent creates them as a
  PostgreSQL role that may create roles and databases and is not a
  superuser. In MariaDB a database's user may use that one database, and
  nothing on any other. A MariaDB that merkeb installed has no users
  without a password and listens on the server itself only. Every Redis
  is a process of its own, run as a system user of its own in a unit
  that makes the rest of the system read-only to it: whoever holds its
  password can make it write its own directory and nothing else. The
  Redis the system's package would start for everybody, without a
  password, is turned off when merkeb installs it. MongoDB is merkeb's
  own copy, downloaded from MongoDB and refused unless it matches the
  checksum merkeb carries; a database's user in it may read and write
  that one database. The scripts that install the four are fixed files
  that only root can change (`/usr/local/lib/merkeb/install-postgres`,
  `install-mysql`, `install-redis` and `install-mongodb`).
- The agent runs as root, which is what lets it give every app a system
  user of its own. An app's files belong to that user alone, so an app can
  read neither merkeb's keys nor another app's code, secrets or data, and
  its `memory` limit is enforced by systemd. Apps are not in containers:
  they share the server's network and its installed programs, so give
  accounts to people you trust with that.
- With a reverse proxy of your own in front of `merkebd`, set
  `MERKEB_BEHIND_PROXY=1` so that addresses in the audit record and the
  login limits are the visitors' and not the proxy's.

## Upgrading

```sh
merkeb upgrade                         # the CLI
merkeb server upgrade root@203.0.113.10   # each server
```

Apps keep running while their server is upgraded. When the new programs do
not start, the previous ones are put back. A CLI that is too old for its
server is told to upgrade.

## Files on a server

| Path | Contents |
| --- | --- |
| `/usr/local/bin/merkebd`, `merkeb-agent` | The programs |
| `/usr/local/lib/merkeb/` | The fixed scripts that install PostgreSQL, MariaDB, Redis, MongoDB and Podman; MongoDB's programs (`mongodb`) |
| `/var/lib/merkeb/containers/` | The images, containers and kept directories of apps run from a Dockerfile |
| `/var/lib/merkeb/mongodb/` | The files of merkeb's MongoDB |
| `/etc/merkeb/` | `merkebd.env`, `agent.toml`, the pinned certificate, Caddy site files, and `installed`: what the setup added to the server |
| `/var/lib/merkeb/server/` | merkeb's own records, uploaded releases, database backups, TLS certificate, keys |
| `/var/lib/merkeb/agent/` | Per app: its releases, its kept files (`data`) and its home; the runtimes installed for apps; the files of each Redis (`redis`) |

Services: `merkebd`, `merkeb-agent`, `caddy`, one `merkeb-app-…` unit per
running app, `postgresql` or `mariadb` once a database of that kind
was needed, one `merkeb-redis-…` unit per Redis, and `merkeb-mongodb`. Their logs are
in `journalctl -u <service>`. Users: `merkeb`, `merkeb-mongodb`, and one `mkb-…` per app and per Redis.

Besides its own files, the setup:

- installs Caddy. Where the system carries none (RHEL-type systems) or
  one from before 2.7 (Debian and Ubuntu), it comes from the repository
  Caddy's makers keep, which the setup adds, and `merkeb server upgrade`
  brings an old one that merkeb installed up to date. It adds a few lines at the top of `/etc/caddy/Caddyfile`
  (marked as merkeb's) that make Caddy take commands on a socket only root
  can open and load the sites of your apps. What the file held is kept;
- installs a compiler, make and git, which many packages need to build;
- adds a 2 GB swap file on a server with less than 2 GB of memory;
- opens ports 80, 443 and the API port in a firewall running on the server;
- installs PostgreSQL when the first database is created, and creates one
  role in it that may create databases and is not a superuser;
- installs MariaDB when the first MySQL database is created;
- installs Redis (or Valkey) when the first Redis is created, and turns
  off the one the package starts for everybody;
- downloads MongoDB when the first MongoDB database is created, and
  brings it to a newer release of the same line when merkeb is upgraded;
- installs Podman when the first app with a Dockerfile is deployed.

### Removing merkeb from a server

```sh
merkeb server uninstall root@203.0.113.10
```

This asks first, then stops the apps and removes merkeb's programs,
services, users and files, the apps' data and their databases, and what
the setup added: Caddy, PostgreSQL, MariaDB, Redis, MongoDB, Podman, the swap file and the firewall
openings, each only when merkeb installed it and nothing else uses it.
What it leaves in place it names. `--keep-data` leaves the releases,
backups, settings and databases; each Redis and MongoDB are stopped with
their files kept, and start again when merkeb is set up on the server again. Download what you want to keep first
(`merkeb server backup`, `merkeb db download`).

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
| `MERKEB_MAX_BACKUP_MB` | `10240` | Largest database backup |
| `MERKEB_KEEP_RELEASES` | `10` | Releases kept per app for rollback |
| `MERKEB_BEHIND_PROXY` | off | Take the client's address from `X-Forwarded-For` |

On a server, these are in `/etc/merkeb/merkebd.env`; lines you add there
are kept when the server is set up or upgraded again.

Agent settings are in [agent.toml.example](agent.toml.example).

## Limits to know about

- The one-command installer supports Linux servers with systemd, on x86_64
  and ARM64. Every change is tested from setup to uninstall on Ubuntu
  (both processors), Debian, Fedora, Arch, and AlmaLinux 9 and 10 with
  SELinux enforcing, which stand for RHEL and Rocky Linux too.
- On Windows and macOS the agent runs when started by hand, for
  development: apps run as the user who started it, without a user or unit
  of their own, without the proxy setup, and `persist` needs a Unix system.
  On Windows, apps are stopped immediately rather than asked to shut down.
- Databases are PostgreSQL, MySQL (MariaDB), MongoDB and Redis (Valkey on
  some systems), on the same server as the app. A MySQL or MongoDB restore
  shows the app the database while it fills; a Redis restore restarts it.
  Redis and MongoDB need a Linux server set up by merkeb, not the agent
  run by hand. MongoDB keeps a log of about 1 GB on disk for its
  transactions, and needs a processor with AVX or ARMv8.2.
- An app from a Dockerfile needs a Linux server set up by merkeb, not
  the agent run by hand. Its container shares the server's network, so
  it listens on `$PORT` or on the `port` in `merkeb.toml`.
- One process of an app on each server it runs on. An app on
  [several servers](#one-app-on-several-servers) answers at each of
  them, but its database, when merkeb made it, is on the first server
  alone: merkeb does not copy a database between servers. The domains
  of such an app get their certificates from Let's Encrypt only, and
  every one of its servers has to run this merkeb: `merkeb server
  upgrade user@host` brings one up to date.
- An app with a fixed `port` is stopped before its new release starts.
- A job runs on the app's first server.
- App logs are kept for 7 days, and the newest 5000 lines per app.
- The automatic addresses depend on sslip.io and share its certificate
  allowance; use your own domain for anything that matters.
- The control server is one machine. When it is down, apps keep running
  and restart after a reboot, but nothing can be deployed until it is
  back or [restored](#losing-the-server).

## Building from source

```sh
cargo build --release
cargo test --workspace     # the end-to-end test needs Node.js
```

`scripts/system-test.sh` uses merkeb the way a person does against a real
Linux machine over SSH, from `merkeb setup` to `merkeb server uninstall`.
It installs and removes software there, so point it only at a machine made
for it. `scripts/system-test-container.sh debian` (or `fedora`, `arch`)
runs it against that distribution booted in a container, and
`scripts/system-test-vm.sh <cloud image>` against a virtual machine, which
is what a system with SELinux takes. CI runs all of them.

The binaries are `target/release/merkeb`, `merkebd` and `merkeb-agent`.

## License

Copyright 2026 Yeabsirashimelis.

merkeb is released under the [Apache License 2.0](LICENSE). You may use, change
and share it, as long as you keep the copyright and license notices.
