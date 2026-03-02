use crate::config;
use crate::output;
use anyhow::Result;

pub fn env_set(key_value: String) -> Result<()> {
    let parts: Vec<&str> = key_value.splitn(2, '=').collect();
    if parts.len() != 2 {
        output::error("Invalid format. Use KEY=VALUE");
        return Ok(());
    }
    let key = parts[0].trim().to_string();
    let value = parts[1].trim().to_string();

    let mut cfg = match config::load_config() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
            return Ok(());
        }
    };

    cfg.env
        .get_or_insert_with(Default::default)
        .insert(key.clone(), value);

    config::save_config(&cfg)?;
    output::success(&format!("Set env var: {key}"));
    Ok(())
}

pub fn env_list() -> Result<()> {
    let cfg = match config::load_config() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
            return Ok(());
        }
    };

    match cfg.env.as_ref() {
        Some(env) => output::print_env_table(env),
        None => output::info("No environment variables set."),
    }

    Ok(())
}

pub fn env_remove(key: String) -> Result<()> {
    let mut cfg = match config::load_config() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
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
        output::success(&format!("Removed env var: {key}"));
    } else {
        output::error(&format!("Env var '{key}' not found."));
    }

    Ok(())
}
