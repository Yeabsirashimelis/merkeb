use actix_web::{App, HttpResponse, HttpServer, Responder, web};
use clap::Parser;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use shared::{AgentHeartbeat, AgentRegistration, Application, NewAppLog};
use std::fs;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::RwLock;

#[derive(Parser, Debug)]
#[command(name = "agent")]
#[command(about = "PaaS Agent - runs on each server to manage applications")]
struct Args {
    /// Path to config file
    #[arg(short, long, default_value = "agent.toml")]
    config: String,

    /// Agent name (overrides config)
    #[arg(long)]
    name: Option<String>,

    /// API key for paasd authentication (overrides config)
    #[arg(long)]
    api_key: Option<String>,

    /// paasd server URL (overrides config)
    #[arg(long)]
    server: Option<String>,

    /// Agent listen port (overrides config)
    #[arg(short, long)]
    port: Option<u16>,

    /// Agent listen host (overrides config)
    #[arg(long)]
    host: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
struct AgentConfig {
    /// Agent name (must match the name used in create-key)
    pub name: String,
    /// API key from paasd create-key command
    pub api_key: String,
    /// paasd server URL
    #[serde(default = "default_server")]
    pub server: String,
    /// Agent listen host
    #[serde(default = "default_host")]
    pub host: String,
    /// Agent listen port
    #[serde(default = "default_port")]
    pub port: u16,
    /// Heartbeat interval in seconds
    #[serde(default = "default_heartbeat_interval")]
    pub heartbeat_interval: u64,
}

fn default_server() -> String {
    "http://127.0.0.1:8080".to_string()
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    8001
}

fn default_heartbeat_interval() -> u64 {
    30
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            name: "local".to_string(),
            api_key: "local-agent-key".to_string(),
            server: default_server(),
            host: default_host(),
            port: default_port(),
            heartbeat_interval: default_heartbeat_interval(),
        }
    }
}

/// Shared state for the agent
struct AgentState {
    config: AgentConfig,
    agent_id: RwLock<Option<uuid::Uuid>>,
}

#[cfg(windows)]
mod job_object {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_BASIC_LIMIT_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Threading::OpenProcess;
    use windows::Win32::System::Threading::{PROCESS_ALL_ACCESS};

    pub fn assign_process_to_job(pid: u32) {
        unsafe {
            // Create a new Job Object
            let job = CreateJobObjectW(None, None).unwrap();

            // Set KILL_ON_JOB_CLOSE so all processes in job die when agent exits
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
                BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
                    LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                    ..Default::default()
                },
                ..Default::default()
            };

            let _ = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &mut info as *mut _ as *mut _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );

            // Open the process and assign to job
            let process = OpenProcess(PROCESS_ALL_ACCESS, false, pid).unwrap();
            let _ = AssignProcessToJobObject(job, HANDLE(process.0));

            println!("Process {} assigned to Job Object (will die with agent)", pid);
        }
    }
}

const MAX_RETRIES: u32 = 3;

/// Get the paasd server URL from the state or fall back to default
fn get_server_url(state: &AgentState) -> String {
    state.config.server.clone()
}

fn detect_port(line: &str) -> Option<i32> {
    let line_lower = line.to_lowercase();

    // Ignore error/warning lines
    if line_lower.contains("error")
        || line_lower.contains("failed")
        || line_lower.contains("refused")
        || line_lower.contains("dial")
        || line_lower.contains("connect")
    {
        return None;
    }

    // Must contain a signal that the server is ready/listening
    let is_server_ready = line_lower.contains("listening")
        || line_lower.contains("started")
        || line_lower.contains("ready")
        || line_lower.contains("running")
        || line_lower.contains("serving")
        || line_lower.contains("local:")
        || line_lower.contains("localhost")
        || line_lower.contains("127.0.0.1");

    if !is_server_ready {
        return None;
    }

    // Pattern 1: "localhost:3000" or "127.0.0.1:3000"
    for prefix in &["localhost:", "127.0.0.1:"] {
        if let Some(idx) = line.find(prefix) {
            let after = &line[idx + prefix.len()..];
            let port_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(port) = port_str.parse::<i32>() {
                if port > 1024 && port < 65536 {
                    return Some(port);
                }
            }
        }
    }

    // Pattern 2: "listening on :8080" or ":8080" (Go style)
    if line_lower.contains("listening") || line_lower.contains("serving") {
        if let Some(colon_pos) = line.rfind(':') {
            let after = &line[colon_pos + 1..];
            let port_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(port) = port_str.parse::<i32>() {
                if port > 1024 && port < 65536 {
                    return Some(port);
                }
            }
        }
    }

    // Pattern 3: "port 3000" or "PORT 3000" (Express, etc.)
    if line_lower.contains("port") {
        let words: Vec<&str> = line.split_whitespace().collect();
        for (i, word) in words.iter().enumerate() {
            if word.to_lowercase() == "port" {
                if let Some(next) = words.get(i + 1) {
                    let port_str: String = next.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if let Ok(port) = port_str.parse::<i32>() {
                        if port > 1024 && port < 65536 {
                            return Some(port);
                        }
                    }
                }
            }
        }
    }

    None
}

async fn update_status(app_id: uuid::Uuid, status: &str, server_url: &str) {
    let client = Client::new();
    let url = format!("{}/internal/apps/{}", server_url, app_id);
    let _ = client
        .patch(&url)
        .json(&serde_json::json!({ "status": status }))
        .send()
        .await;
}

async fn send_log(log: NewAppLog, server_url: &str) {
    let client = Client::new();
    let url = format!("{}/internal/apps/{}/logs", server_url, log.app_id);
    if let Err(e) = client.post(&url).json(&log).send().await {
        eprintln!("Failed to send log to paasd: {}", e);
    }
}

async fn spawn_app(app: Application, attempt: u32, server_url: String) {
    let app_id = app.id.unwrap();
    let parts: Vec<&str> = app.command.split_whitespace().collect();
    if parts.is_empty() {
        eprintln!("Empty command");
        return;
    }

    // On Windows, npm/npx/yarn are .cmd files and need special handling
    let raw_program = parts[0].to_string();
    #[cfg(target_os = "windows")]
    let program = match raw_program.as_str() {
        "npm" => "npm.cmd".to_string(),
        "npx" => "npx.cmd".to_string(),
        "yarn" => "yarn.cmd".to_string(),
        "pnpm" => "pnpm.cmd".to_string(),
        _ => raw_program,
    };
    #[cfg(not(target_os = "windows"))]
    let program = raw_program;

    let args: Vec<String> = parts[1..].iter().map(|s| s.to_string()).collect();

    let mut cmd = Command::new(&program);
    cmd.args(&args)
        .current_dir(&app.working_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(env_obj) = &app.env_vars {
        if let Some(map) = env_obj.as_object() {
            for (key, val) in map {
                if let Some(val_str) = val.as_str() {
                    cmd.env(key, val_str);
                }
            }
        }
    }

    let mut process = match cmd.spawn() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Failed to execute process: {}", e);
            update_status(app_id, "CRASHED", &server_url).await;
            return;
        }
    };

    let pid = process.id().unwrap_or(0);
    println!("Application started with PID: {} (attempt {}/{})", pid, attempt, MAX_RETRIES);

    // Assign to Job Object so child processes die when agent stops (Windows only)
    #[cfg(windows)]
    job_object::assign_process_to_job(pid);

    // Send PID and update status to RUNNING
    let client_pid = Client::new();
    let patch_url = format!("{}/internal/apps/{}", server_url, app_id);
    let patch_body = serde_json::json!({ "pid": pid as i32, "status": "RUNNING" });
    if let Err(e) = client_pid.patch(&patch_url).json(&patch_body).send().await {
        eprintln!("Failed to update PID and status: {}", e);
    }

    let stdout = process.stdout.take();
    let stderr = process.stderr.take();
    let app_id_stdout = app_id;
    let app_id_stderr = app_id;
    let server_url_stdout = server_url.clone();
    let server_url_stderr = server_url.clone();

    if let Some(stdout) = stdout {
        tokio::spawn(async move {
            let reader = BufReader::new(stdout);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                println!("[stdout] {}", line);
                if let Some(port) = detect_port(&line) {
                    println!("Detected app running on port {}", port);
                    let client = Client::new();
                    let url = format!("{}/internal/apps/{}", server_url_stdout, app_id_stdout);
                    let _ = client
                        .patch(&url)
                        .json(&serde_json::json!({ "port": port }))
                        .send()
                        .await;
                }
                send_log(NewAppLog {
                    app_id: app_id_stdout,
                    stream: "stdout".to_string(),
                    message: line,
                }, &server_url_stdout)
                .await;
            }
        });
    }

    if let Some(stderr) = stderr {
        tokio::spawn(async move {
            let reader = BufReader::new(stderr);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                println!("[stderr] {}", line);
                if let Some(port) = detect_port(&line) {
                    println!("Detected app running on port {}", port);
                    let client = Client::new();
                    let url = format!("{}/internal/apps/{}", server_url_stderr, app_id_stderr);
                    let _ = client
                        .patch(&url)
                        .json(&serde_json::json!({ "port": port }))
                        .send()
                        .await;
                }
                send_log(NewAppLog {
                    app_id: app_id_stderr,
                    stream: "stderr".to_string(),
                    message: line,
                }, &server_url_stderr)
                .await;
            }
        });
    }

    let status = process.wait().await;

    match status {
        Ok(exit_status) if exit_status.success() => {
            println!("Application exited cleanly.");
            update_status(app_id, "STOPPED", &server_url).await;
        }
        _ => {
            // Check if the app was intentionally stopped before restarting
            let client = Client::new();
            let url = format!("{}/internal/apps/{}", server_url, app_id);
            let is_intentionally_stopped = if let Ok(res) = client.get(&url).send().await {
                if let Ok(body) = res.json::<serde_json::Value>().await {
                    body["status"].as_str().unwrap_or("") == "STOPPED"
                } else {
                    false
                }
            } else {
                false
            };

            if is_intentionally_stopped {
                println!("Process was intentionally stopped. Not restarting.");
                return;
            }

            if attempt < MAX_RETRIES {
                println!(
                    "Application crashed! Restarting... (attempt {}/{})",
                    attempt + 1,
                    MAX_RETRIES
                );
                send_log(NewAppLog {
                    app_id,
                    stream: "stderr".to_string(),
                    message: format!(
                        "[PaaS] App crashed. Restarting... (attempt {}/{})",
                        attempt + 1,
                        MAX_RETRIES
                    ),
                }, &server_url)
                .await;
                tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                Box::pin(spawn_app(app, attempt + 1, server_url)).await;
            } else {
                eprintln!(
                    "Application crashed after {} attempts. Marking as CRASHED.",
                    MAX_RETRIES
                );
                send_log(NewAppLog {
                    app_id,
                    stream: "stderr".to_string(),
                    message: format!(
                        "[PaaS] App crashed after {} attempts. Giving up.",
                        MAX_RETRIES
                    ),
                }, &server_url)
                .await;
                update_status(app_id, "CRASHED", &server_url).await;
            }
        }
    }
}

async fn run_program(
    state: web::Data<Arc<AgentState>>,
    app: web::Json<Application>,
) -> impl Responder {
    let app = app.into_inner();
    println!("Starting application: {}", app.name);
    println!("Working directory: {}", app.working_dir);
    println!("Command: {}", app.command);

    let server_url = get_server_url(&state);
    tokio::spawn(async move {
        spawn_app(app, 1, server_url).await;
    });

    HttpResponse::Ok().finish()
}

async fn stop_program(body: web::Json<serde_json::Value>) -> impl Responder {
    let pid = match body.get("pid").and_then(|p| p.as_i64()) {
        Some(p) => p as u32,
        None => return HttpResponse::BadRequest().body("Missing pid"),
    };

    println!("Killing process with PID: {}", pid);

    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F", "/T"])
        .output();

    #[cfg(not(target_os = "windows"))]
    let result = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .output();

    match result {
        Ok(_) => {
            println!("Process {} killed successfully", pid);
            HttpResponse::Ok().finish()
        }
        Err(e) => {
            eprintln!("Failed to kill process {}: {}", pid, e);
            HttpResponse::InternalServerError().finish()
        }
    }
}

async fn check_status(path: web::Path<u32>) -> impl Responder {
    let pid = path.into_inner();

    #[cfg(target_os = "windows")]
    let is_alive = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {}", pid), "/NH"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
        .unwrap_or(false);

    #[cfg(not(target_os = "windows"))]
    let is_alive = std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    if is_alive {
        HttpResponse::Ok().json(serde_json::json!({ "status": "RUNNING" }))
    } else {
        HttpResponse::Ok().json(serde_json::json!({ "status": "STOPPED" }))
    }
}

/// Register the agent with paasd
async fn register_agent(config: &AgentConfig) -> Result<uuid::Uuid, String> {
    let client = Client::new();
    let url = format!("{}/agents/register", config.server);

    let registration = AgentRegistration {
        name: config.name.clone(),
        host: config.host.clone(),
        port: config.port as i32,
        capabilities: Some(serde_json::json!({
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        })),
    };

    match client
        .post(&url)
        .header("X-API-Key", &config.api_key)
        .json(&registration)
        .send()
        .await
    {
        Ok(res) if res.status().is_success() => {
            let body: serde_json::Value = res.json().await.map_err(|e| e.to_string())?;
            let id_str = body["id"].as_str().ok_or("Missing agent id in response")?;
            uuid::Uuid::parse_str(id_str).map_err(|e| e.to_string())
        }
        Ok(res) => {
            let status = res.status();
            let body = res.text().await.unwrap_or_default();
            Err(format!("Registration failed: {} - {}", status, body))
        }
        Err(e) => Err(format!("Failed to connect to paasd: {}", e)),
    }
}

/// Send heartbeat to paasd
async fn send_heartbeat(config: &AgentConfig, agent_id: uuid::Uuid) -> Result<(), String> {
    let client = Client::new();
    let url = format!("{}/agents/{}/heartbeat", config.server, agent_id);

    let heartbeat = AgentHeartbeat {
        capabilities: Some(serde_json::json!({
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        })),
    };

    match client
        .post(&url)
        .header("X-API-Key", &config.api_key)
        .json(&heartbeat)
        .send()
        .await
    {
        Ok(res) if res.status().is_success() => Ok(()),
        Ok(res) => {
            let status = res.status();
            let body = res.text().await.unwrap_or_default();
            Err(format!("Heartbeat failed: {} - {}", status, body))
        }
        Err(e) => Err(format!("Failed to send heartbeat: {}", e)),
    }
}

/// Load config from file, with CLI overrides
fn load_config(args: &Args) -> AgentConfig {
    // Try to load from config file
    let mut config = if let Ok(contents) = fs::read_to_string(&args.config) {
        match toml::from_str::<AgentConfig>(&contents) {
            Ok(c) => {
                println!("Loaded config from {}", args.config);
                c
            }
            Err(e) => {
                eprintln!("Failed to parse config file: {}. Using defaults.", e);
                AgentConfig::default()
            }
        }
    } else {
        println!("No config file found at {}. Using defaults.", args.config);
        AgentConfig::default()
    };

    // Apply CLI overrides
    if let Some(name) = &args.name {
        config.name = name.clone();
    }
    if let Some(api_key) = &args.api_key {
        config.api_key = api_key.clone();
    }
    if let Some(server) = &args.server {
        config.server = server.clone();
    }
    if let Some(port) = args.port {
        config.port = port;
    }
    if let Some(host) = &args.host {
        config.host = host.clone();
    }

    config
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let args = Args::parse();
    let config = load_config(&args);

    println!("Agent '{}' starting...", config.name);
    println!("  Server: {}", config.server);
    println!("  Host: {}", config.host);
    println!("  Port: {}", config.port);

    // Create shared state
    let state = Arc::new(AgentState {
        config: config.clone(),
        agent_id: RwLock::new(None),
    });

    // Register with paasd
    println!("Registering with paasd at {}...", config.server);
    match register_agent(&config).await {
        Ok(agent_id) => {
            println!("Registered successfully with ID: {}", agent_id);
            *state.agent_id.write().await = Some(agent_id);

            // Start heartbeat task
            let heartbeat_state = state.clone();
            let heartbeat_config = config.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(tokio::time::Duration::from_secs(
                        heartbeat_config.heartbeat_interval,
                    ))
                    .await;

                    if let Some(id) = *heartbeat_state.agent_id.read().await {
                        if let Err(e) = send_heartbeat(&heartbeat_config, id).await {
                            eprintln!("Heartbeat error: {}", e);
                        }
                    }
                }
            });
        }
        Err(e) => {
            eprintln!("Warning: Failed to register with paasd: {}", e);
            eprintln!("Agent will continue running but may not receive remote deployments.");
        }
    }

    let addr = (config.host.as_str(), config.port);
    println!("Agent is bound to http://{}:{}", addr.0, addr.1);

    let state_data = web::Data::new(state);

    HttpServer::new(move || {
        App::new()
            .app_data(state_data.clone())
            .route("/run", web::post().to(run_program))
            .route("/stop", web::post().to(stop_program))
            .route("/status/{pid}", web::get().to(check_status))
    })
    .bind(addr)?
    .run()
    .await
}
