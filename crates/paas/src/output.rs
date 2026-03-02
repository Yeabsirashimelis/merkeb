/// ANSI color/style codes — no external dependencies needed.
const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const BLUE: &str = "\x1b[34m";
const CYAN: &str = "\x1b[36m";

// ── Basic message helpers ────────────────────────────────────────────────────

/// ✔ Green success message printed to stdout.
pub fn success(msg: &str) {
    println!("{GREEN}{BOLD}✔{RESET} {msg}");
}

/// ✖ Red error message printed to stderr.
pub fn error(msg: &str) {
    eprintln!("{RED}{BOLD}✖{RESET} {msg}");
}

/// → Cyan informational message printed to stdout.
pub fn info(msg: &str) {
    println!("{CYAN}→{RESET} {msg}");
}

/// ⚠ Yellow warning message printed to stdout.
pub fn warn(msg: &str) {
    println!("{YELLOW}{BOLD}⚠{RESET}  {msg}");
}

/// Dimmed hint / tip line printed to stdout.
pub fn hint(msg: &str) {
    println!("{DIM}  {msg}{RESET}");
}

// ── Status badge ─────────────────────────────────────────────────────────────

/// Return a coloured, bold status string suitable for inline use.
pub fn status_badge(status: &str) -> String {
    let (color, label) = match status.to_uppercase().as_str() {
        "RUNNING" => (GREEN, "RUNNING"),
        "PENDING" => (BLUE, "PENDING"),
        "STOPPED" => (YELLOW, "STOPPED"),
        "CRASHED" | "FAILED" => (RED, status),
        _ => (DIM, status),
    };
    format!("{color}{BOLD}{label}{RESET}")
}

// ── Structured output helpers ─────────────────────────────────────────────────

/// Print a key/value row used inside tables.
fn kv(key: &str, value: &str) {
    println!("  {BOLD}{key:<10}{RESET} {value}");
}

/// Print the full status table shown by `paas status`.
pub fn print_status_table(
    name: &str,
    id: &str,
    status: &str,
    pid: Option<i64>,
    port: i64,
    command: &str,
) {
    println!("{BOLD}Application status{RESET}");
    println!("{DIM}{}{RESET}", "─".repeat(40));
    kv("Name", name);
    kv("ID", id);
    kv("Status", &status_badge(status));
    kv("PID", &pid.map(|p| p.to_string()).unwrap_or_else(|| "none".into()));
    kv("Port", &port.to_string());
    kv("Command", command);
    println!("{DIM}{}{RESET}", "─".repeat(40));
}

/// Print a single log line with coloured stream prefix.
pub fn print_log_line(stream: &str, timestamp: &str, message: &str) {
    let (color, tag) = if stream == "stderr" {
        (RED, "[ERR]")
    } else {
        (GREEN, "[OUT]")
    };
    println!("{DIM}{timestamp}{RESET} {color}{tag}{RESET} {message}");
}

/// Print the env-var table shown by `paas env list`.
pub fn print_env_table(env: &std::collections::HashMap<String, String>) {
    if env.is_empty() {
        info("No environment variables set.");
        return;
    }
    println!("{BOLD}Environment variables{RESET}");
    println!("{DIM}{}{RESET}", "─".repeat(40));

    // Sort for consistent display
    let mut pairs: Vec<(&String, &String)> = env.iter().collect();
    pairs.sort_by_key(|(k, _)| k.as_str());

    for (key, val) in pairs {
        println!("  {CYAN}{BOLD}{key}{RESET} = {val}");
    }
    println!("{DIM}{}{RESET}", "─".repeat(40));
}

/// Print a "project already deployed" notice with actionable hints.
pub fn print_already_deployed(id: &str) {
    warn(&format!("Project already deployed (id: {id})."));
    hint("To restart it,         use `paas redeploy`");
    hint("To stop it,            use `paas stop`");
    hint("To deploy as new app,  remove the `id` line from paas.toml");
}

/// Print the running app info block after a successful deploy/redeploy.
pub fn print_running(port: i64, name: &str) {
    if port > 0 {
        success(&format!("{name} is running on port {port}"));
        hint(&format!("Local: http://localhost:{port}"));
    } else {
        success(&format!("{name} is running."));
        hint("Port not yet detected — check `paas logs` for the actual port.");
    }
}
