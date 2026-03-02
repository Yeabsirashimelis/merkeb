use crate::config;
use anyhow::Result;

pub fn env_set(key_value: String) -> Result<()> {
    let parts: Vec<&str> = key_value.splitn(2, '=').collect();
    if parts.len() != 2 {
        eprintln!("Invalid format. Use KEY=VALUE");
        return Ok(());
    }
    let key = parts[0].trim().to_string();
    let value = parts[1].trim().to_string();

    let mut cfg = match config::load_config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", e);
            return Ok(());
        }
    };

    cfg.env
        .get_or_insert_with(Default::default)
        .insert(key.clone(), value);

    config::save_config(&cfg)?;
    println!("Set env var: {}", key);
    Ok(())
}

pub fn env_list() -> Result<()> {
    let cfg = match config::load_config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", e);
            return Ok(());
        }
    };

    match cfg.env.as_ref() {
        Some(env) if !env.is_empty() => {
            println!("Environment variables:");
            for (key, val) in env {
                println!("  {} = {}", key, val);
            }
        }
        _ => println!("No environment variables set."),
    }

    Ok(())
}

pub fn env_remove(key: String) -> Result<()> {
    let mut cfg = match config::load_config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", e);
            return Ok(());
        }
    };

    let removed = cfg
        .env
        .as_mut()
        .and_then(|env| env.remove(&key))
        .is_some();

    if removed {
        config::save_config(&cfg)?;
        println!("Removed env var: {}", key);
    } else {
        eprintln!("Env var '{}' not found.", key);
    }

    Ok(())
}
