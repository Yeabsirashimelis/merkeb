use crate::config;
use crate::output;
use anyhow::{Result, bail};

fn valid_name(key: &str) -> bool {
    !key.is_empty()
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !key.chars().next().is_some_and(|c| c.is_ascii_digit())
}

pub fn env_set(key_value: String) -> Result<()> {
    let Some((key, value)) = key_value.split_once('=') else {
        bail!("Use KEY=VALUE, for example `merkeb env set API_URL=https://example.com`.");
    };
    let key = key.trim().to_string();
    if !valid_name(&key) {
        bail!(
            "'{key}' is not a valid variable name. Use letters, digits and '_', not starting with a digit."
        );
    }

    let mut cfg = config::load_config()?;
    cfg.env
        .get_or_insert_with(Default::default)
        .insert(key.clone(), value.to_string());
    config::save_config(&cfg)?;

    output::success(&format!("Set {key} in merkeb.toml"));
    output::hint("Run `merkeb deploy` to apply it.");
    Ok(())
}

pub fn env_list() -> Result<()> {
    let cfg = config::load_config()?;
    output::print_env_table(&cfg.env.unwrap_or_default());
    Ok(())
}

pub fn env_remove(key: String) -> Result<()> {
    let mut cfg = config::load_config()?;
    let removed = cfg.env.as_mut().and_then(|env| env.remove(&key)).is_some();
    if !removed {
        bail!("'{key}' is not set in merkeb.toml.");
    }
    if cfg.env.as_ref().is_some_and(|env| env.is_empty()) {
        cfg.env = None;
    }
    config::save_config(&cfg)?;

    output::success(&format!("Removed {key} from merkeb.toml"));
    output::hint("Run `merkeb deploy` to apply it.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variable_names() {
        assert!(valid_name("DATABASE_URL"));
        assert!(valid_name("_private"));
        assert!(!valid_name("1ST"));
        assert!(!valid_name("WITH SPACE"));
        assert!(!valid_name("DASH-ED"));
        assert!(!valid_name(""));
    }
}
