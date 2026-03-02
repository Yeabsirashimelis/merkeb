use crate::output;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

fn prompt_command(runtime: &str) -> String {
    print!(
        "Could not auto-detect entry point for {}. Enter the run command: ",
        runtime
    );
    io::stdout().flush().unwrap();
    let mut input = String::new();
    io::stdin().read_line(&mut input).unwrap();
    input.trim().to_string()
}

fn detect_go_command() -> String {
    if Path::new("main.go").exists() {
        return "go run main.go".to_string();
    }

    if Path::new("cmd").exists() {
        let cmd_entry = fs::read_dir("cmd")
            .ok()
            .and_then(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .find(|e| e.path().join("main.go").exists())
                    .map(|e| e.file_name().to_string_lossy().to_string())
            });

        if let Some(subdir) = cmd_entry {
            return format!("go run ./cmd/{}/...", subdir);
        }
    }

    prompt_command("Go")
}

pub fn init_project() -> anyhow::Result<()> {
    output::info("Initialising project…");

    let runtime = if Path::new("package.json").exists() {
        "node"
    } else if Path::new("Cargo.toml").exists() {
        "rust"
    } else if Path::new("pyproject.toml").exists() || Path::new("requirements.txt").exists() {
        "python"
    } else if Path::new("go.mod").exists() {
        "go"
    } else {
        "unknown"
    };

    if runtime == "unknown" {
        output::warn("Could not detect project type. Please create a paas.toml manually.");
        return Ok(());
    }

    let current_dir: PathBuf = std::env::current_dir()?;
    let folder_name = current_dir
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("Could not get folder name"))?
        .to_string_lossy()
        .to_string();

    let command = match runtime {
        "node" => "npm run dev".to_string(),
        "rust" => "cargo run".to_string(),
        "python" => "python main.py".to_string(),
        "go" => detect_go_command(),
        _ => prompt_command(runtime),
    };

    // Auto-import env vars from .env file if it exists
    let env_section = if Path::new(".env").exists() {
        let env_content = fs::read_to_string(".env").unwrap_or_default();
        let mut env_lines = String::from("[env]\n");
        for line in env_content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim();
                let value = value.trim().trim_matches('"').trim_matches('\'');
                env_lines.push_str(&format!("{} = \"{}\"\n", key, value));
            }
        }
        output::success("Imported env vars from .env file.");
        env_lines
    } else {
        "[env]\n# DB_HOST = \"localhost\"\n# DB_PORT = \"5432\"\n".to_string()
    };

    let config_content = format!(
        "name = \"{}\"\nruntime = \"{}\"\ncommand = \"{}\"\nport = 3000\n\n{}\n",
        folder_name, runtime, command, env_section
    );

    if Path::new("paas.toml").exists() {
        output::warn("paas.toml already exists — skipping creation.");
    } else {
        fs::write("paas.toml", config_content)?;
        output::success("Created paas.toml");
    }

    output::success("Project initialised successfully.");
    println!();
    println!("  {BOLD}Name{RESET}     {folder_name}",
        BOLD = "\x1b[1m", RESET = "\x1b[0m");
    println!("  {BOLD}Runtime{RESET}  {runtime}",
        BOLD = "\x1b[1m", RESET = "\x1b[0m");
    println!("  {BOLD}Command{RESET}  {command}",
        BOLD = "\x1b[1m", RESET = "\x1b[0m");
    println!();

    let port_note = match runtime {
        "node" => "For Next.js/Vite: set port in your package.json script, e.g. `next dev --port 3000`",
        "go" => "For Go: listen on the port in paas.toml, e.g. http.ListenAndServe(\":3000\", nil)",
        "python" => "For Python: listen on the port in paas.toml, e.g. app.run(port=3000)",
        "rust" => "For Rust: listen on the port in paas.toml",
        _ => "",
    };
    if !port_note.is_empty() {
        output::hint(port_note);
    }

    Ok(())
}
