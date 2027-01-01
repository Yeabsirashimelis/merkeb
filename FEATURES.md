# Feature status

What merkeb does today, and what is planned next. The README explains how
to use the features listed as done.

## Done

### Deploying
- [x] `merkeb deploy` packs the project, uploads it, builds it and starts it
- [x] `build` step run on the server before the first start of a release
- [x] Deploying with no `merkeb.toml`: Node.js, Python, Go and Rust projects
      and their common frameworks are recognised, with build, migration and
      start commands worked out (`merkeb init` writes the file without deploying)
- [x] Runtimes installed on the server per project: Node.js, Python, Go, Rust,
      Bun, Deno, pnpm, Yarn
- [x] `release` command run before each start, for migrations
- [x] Static sites served from the build output
- [x] Projects with several services deployed from their root, with the
      addresses they use to reach each other filled in
- [x] `.env` offered for import as secrets at every deploy; placeholders,
      development switches and addresses of your own computer left out
- [x] `.gitignore` and `.merkebignore` respected when packing; `.env` files
      and personal keys kept back, and the deploy says what it kept back
- [x] Releases kept on the server; `merkeb releases`, `merkeb rollback [version]`
- [x] Ports chosen by the server, so apps on one server never collide
- [x] One app on several servers (`also_on`): each shares the
      requests out, over port 443 with certificates of merkeb's own;
      a release reaches the others once it runs on the first
- [x] Every server of an app answers for its domains with a certificate
      of its own: a domain with a DNS record for each goes on working
      when any of them is down, the first included; `merkeb domain
      list` says which servers a domain leads to
- [x] Its databases stay on the first server and are used from every
      one: the others reach them through a port of their own, over
      port 443 with the same certificates
- [x] The running release serves until the new one answers; a failed build
      or start changes nothing
- [x] No new release when nothing changed (`--force` makes one)
- [x] Dependencies reused from the last release when they did not change
- [x] Files kept from one release to the next (`persist`)
- [x] Background workers with no port (`worker`)
- [x] One failing service does not stop the others of a project, and the
      deploy says which failed
- [x] Projects in languages merkeb cannot install are built from their
      Dockerfile and run as a container (Podman, no Docker service):
      the port and the volumes are read from the Dockerfile, each app's
      containers run as users of their own, and images go with their
      releases. Without a Dockerfile they are refused with what to
      write, never deployed on a guess

### Running
- [x] Supervision: restart on crash with a growing delay, give up after 5
      crashes in a row, reset the count after a stable run
- [x] Apps keep running while the agent restarts or is upgraded
- [x] Apps come back after a reboot, also when the control server is away
- [x] A user and a systemd unit per app, with an enforced memory limit
- [x] Graceful stop on Linux and macOS: SIGTERM, then SIGKILL after `stop_timeout`
- [x] HTTP health checks (`health_path`), shown in `merkeb status`, with restart
      after 3 failures in a row
- [x] `start`, `stop`, `restart`, `delete`
- [x] Logs stored on the server for 7 days; `merkeb logs`, `merkeb logs -f`
- [x] Memory and processor use of each app, read from the kernel's own
      count for it, kept for a week (`merkeb metrics`, and charts in the
      dashboard)

### Configuration
- [x] Environment variables in `merkeb.toml` (`merkeb env`)
- [x] Encrypted secrets stored on the server (`merkeb secret`)
- [x] Logins at container registries, for Dockerfiles that start from
      private images (`merkeb registry login`): encrypted on the control
      server, given to a build, never kept on an app's server
- [x] Misspelt settings in `merkeb.toml` reported; comments in it kept

### Databases
- [x] PostgreSQL databases on the app's server, created by the deploy that
      needs one, installed on first use (`merkeb db`)
- [x] Daily backups, backups on demand, download, restore from a backup or a
      dump file, with the previous contents saved first
- [x] A copy before every release command (migration)
- [x] Restores go into a new database and switch only when complete
- [x] MySQL databases, served by MariaDB, with the same backups and
      restores; an app can have a PostgreSQL and a MySQL database
- [x] Redis: a server of its own for each database, with its own port,
      password, system user and files, every write kept on disk, and the
      same backups and restores
- [x] MongoDB: merkeb's own copy from MongoDB's downloads, checked
      against checksums, as a replica set of one so transactions work,
      with a user for each database and the same backups and restores
- [x] A restored dump is loaded shut off from the server, as the
      database's own user
- [x] Backups, running releases and the server's own data copied to S3
      storage outside the server (`merkeb offsite`)
- [x] A lost server brought back on a new machine from one sealed file or
      from that storage (`merkeb setup --restore`, `--restore-offsite`)

### Reaching apps
- [x] An HTTPS address for every app without DNS setup
- [x] One app served under a path of another's address (`[mounts]`)
- [x] Custom domains (`merkeb domain`), checked to lead to the server
- [x] Automatic HTTPS through Caddy, managed by the agent; the reason a
      certificate was refused is written to the app's log
- [x] A current Caddy on every server: where the system's own is from
      before 2.7 or missing, it comes from Caddy's own repository
- [x] Addresses checked from your computer after a deploy
- [x] Servers with only an IPv6 address
- [x] Static sites on servers without Caddy

### Servers
- [x] `merkeb setup user@host`: one-command install of the first server
- [x] `merkeb server add name user@host`: add more servers
- [x] `merkeb server upgrade user@host`, going back when the new programs
      do not start
- [x] `merkeb server uninstall user@host`: removes what the setup added
- [x] `merkeb server backup`, `merkeb server reset-password`
- [x] Ports opened in a firewall running on the server, and tried from
      your computer
- [x] Runtimes kept current, installed side by side, removed when unused
- [x] systemd services, started at boot
- [x] Swap space and build tools added by the setup where they are missing
- [x] Agents connect out to the control server; they have no listening port

### Accounts and security
- [x] Accounts with bcrypt passwords and expiring login tokens
- [x] Teams: accounts that work on the same apps and databases, each as
      a viewer, a developer or an owner (`merkeb team`)
- [x] First account is the administrator; registration closed afterwards
- [x] Each user sees and controls only their own apps and databases, on
      the servers they were let onto (`merkeb server grant`)
- [x] Access tokens for scripts and CI (`merkeb token`)
- [x] Deploying on every push to GitHub, set up by one command
- [x] The same from GitLab (`merkeb gitlab`, also a GitLab of your own)
      and Bitbucket (`merkeb bitbucket`): the deploy is added to the
      pipeline that is there without changing anything else in it
- [x] A preview of every pull request: the project deployed a second
      time beside its apps, with its own address, its own empty
      databases and the app's secrets, its address in a comment under
      the pull request, deleted when the pull request is closed
      (`merkeb github --previews`, `merkeb deploy --preview`)
- [x] The same for every merge request on GitLab
      (`merkeb gitlab --previews`): its address on the merge request,
      deleted when the merge request is merged or closed
- [x] A dashboard in the browser, served from your own computer with the
      CLI's login, so the server gets no web page to guard
      (`merkeb dashboard`)
- [x] Password changes, resets, and a limit on wrong guesses
- [x] An audit record of every change (`merkeb audit`)
- [x] Scheduled jobs: commands of an app run on a cron schedule on its
      server, in UTC or on the clock of a time zone (`timezone`, with
      daylight saving handled), with a time limit, never two runs of one job at once, run
      on request (`merkeb jobs run`), with the history of each and an
      alert when one fails; kept running while the control server is away
- [x] Alerts when an app goes down, a release does not start, an app
      keeps being restarted or a server goes offline, and when it is
      back: to Slack, Discord, Microsoft Teams, Telegram, ntfy, email or any webhook, with
      retries (`merkeb alerts`, and in the dashboard)
- [x] The stored login encrypted on Windows
- [x] Per-server agent keys, stored as digests, rotatable
- [x] TLS between CLI, agents and control server, with a pinned self-signed
      certificate or your own, renewed without a restart

### Distribution
- [x] Install scripts for Linux, macOS and Windows
- [x] Release builds for Linux (x86_64, aarch64), macOS (x86_64, aarch64) and
      Windows (x86_64)
- [x] `merkeb upgrade`, `merkeb version`
- [x] CI on Linux, Windows and macOS, with an end-to-end test, and a test
      from setup to uninstall on Ubuntu (x86_64 and ARM64), Debian, Fedora,
      Arch, and AlmaLinux 9 and 10 with SELinux enforcing

## Planned

- [ ] One-command server install on Windows (the agent already runs there
      when started by hand)
- [ ] A domain of merkeb's own for automatic addresses, with its own
      certificate allowance
- [ ] Log retention settings and log search
