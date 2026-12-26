# Feature status

What merkeb does today, and what is planned next. The README explains how
to use the features listed as done.

## Done

### Deploying
- [x] `merkeb deploy` packs the project, uploads it, builds it and starts it
- [x] `build` step run on the server before the first start of a release
- [x] `merkeb init` detects Node.js, Python, Go and Rust projects
- [x] `.gitignore` and `.merkebignore` respected when packing
- [x] Releases kept on the server; `merkeb releases`, `merkeb rollback [version]`
- [x] Port conflicts between apps on the same server are refused

### Running
- [x] Supervision: restart on crash with a growing delay, give up after 5
      crashes in a row, reset the count after a stable run
- [x] Apps come back after the agent or the server restarts
- [x] Graceful stop on Linux and macOS: SIGTERM, then SIGKILL after `stop_timeout`
- [x] HTTP health checks (`health_path`), shown in `merkeb status`, with restart
      after 3 failures in a row
- [x] `start`, `stop`, `restart`, `delete`
- [x] Logs stored on the server; `merkeb logs`, `merkeb logs -f`

### Configuration
- [x] Environment variables in `merkeb.toml` (`merkeb env`)
- [x] Encrypted secrets stored on the server (`merkeb secret`)

### Reaching apps
- [x] Custom domains (`merkeb domain`)
- [x] Automatic HTTPS through Caddy, managed by the agent

### Servers
- [x] `merkeb setup user@host`: one-command install of the first server
- [x] `merkeb server add name user@host`: add more servers
- [x] `merkeb server upgrade user@host`
- [x] systemd services, started at boot
- [x] Agents connect out to the control server; they have no listening port

### Accounts and security
- [x] Accounts with bcrypt passwords and expiring login tokens
- [x] First account is the administrator; registration closed afterwards
- [x] Each user sees and controls only their own apps
- [x] Per-server agent keys, stored as digests, rotatable
- [x] TLS between CLI, agents and control server, with a pinned self-signed
      certificate or your own

### Distribution
- [x] Install scripts for Linux, macOS and Windows
- [x] Release builds for Linux (x86_64, aarch64), macOS (x86_64, aarch64) and
      Windows (x86_64)
- [x] `merkeb upgrade`, `merkeb version`
- [x] CI on Linux, Windows and macOS, with an end-to-end test

## Planned

- [ ] One-command server install on Windows (the agent already runs there
      when started by hand)
- [ ] Zero-downtime deploys: start the new release before stopping the old
- [ ] Web dashboard
- [ ] CPU and memory metrics per app
- [ ] Teams and roles beyond administrator and user
- [ ] Docker images as an alternative to running processes directly
- [ ] Scheduled jobs
- [ ] Several instances of one app, across servers
- [ ] Log retention settings and log search
- [ ] Deploying from a Git push
