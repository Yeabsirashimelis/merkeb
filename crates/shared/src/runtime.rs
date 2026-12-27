//! The language runtimes an app needs, as written in `merkeb.toml`:
//! `runtime = "node@22"` or `runtime = "python@3.12, node@22"`.
//!
//! The agent installs them on the server before it builds or starts the app.

use std::fmt;

/// Runtimes the agent can install, each with the version used when the
/// project does not ask for one.
pub const SUPPORTED: &[(&str, &str)] = &[
    ("node", "24"),
    ("python", "3.13"),
    ("go", "latest"),
    ("rust", "stable"),
    ("bun", "latest"),
    ("deno", "latest"),
    // Package managers a Node.js project may ask for next to `node`.
    ("pnpm", "latest"),
    ("yarn", "latest"),
];

/// Written instead of a runtime to use whatever is installed on the server.
pub const SYSTEM: &str = "system";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runtime {
    pub tool: String,
    pub version: String,
}

impl fmt::Display for Runtime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.tool, self.version)
    }
}

/// The version used for `tool` when none is given, if the tool is supported.
pub fn default_version(tool: &str) -> Option<&'static str> {
    SUPPORTED
        .iter()
        .find(|(name, _)| *name == tool)
        .map(|(_, version)| *version)
}

fn supported_names() -> String {
    SUPPORTED
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parse a `runtime` value. An empty value or `system` means "install
/// nothing", which gives an empty list.
pub fn parse(value: &str) -> Result<Vec<Runtime>, String> {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case(SYSTEM) {
        return Ok(Vec::new());
    }

    let mut runtimes: Vec<Runtime> = Vec::new();
    for part in value.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (tool, version) = match part.split_once('@') {
            Some((tool, version)) => (tool.trim(), Some(version.trim())),
            None => (part, None),
        };
        let tool = tool.to_ascii_lowercase();
        let Some(default) = default_version(&tool) else {
            return Err(format!(
                "unknown runtime '{tool}'. Supported: {}. Use \"{SYSTEM}\" to run with what is installed on the server.",
                supported_names()
            ));
        };
        let version = match version {
            Some("") => return Err(format!("runtime '{tool}@' has no version after the '@'")),
            Some(version) => version.trim_start_matches('v'),
            None => default,
        };
        let valid = version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        if !valid || version.len() > 40 {
            return Err(format!("'{version}' is not a valid version for {tool}"));
        }
        if runtimes.iter().any(|r| r.tool == tool) {
            return Err(format!("runtime '{tool}' is listed twice"));
        }
        runtimes.push(Runtime {
            tool,
            version: version.to_string(),
        });
    }
    Ok(runtimes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(value: &str) -> Vec<String> {
        parse(value)
            .unwrap()
            .iter()
            .map(|r| r.to_string())
            .collect()
    }

    #[test]
    fn versions_are_read_and_defaulted() {
        assert_eq!(names("node@22"), ["node@22"]);
        assert_eq!(names("node"), ["node@24"]);
        assert_eq!(
            names(" Python@3.12 , node@v20.11.0 "),
            ["python@3.12", "node@20.11.0"]
        );
        assert_eq!(names("rust"), ["rust@stable"]);
    }

    #[test]
    fn package_managers_install_next_to_node() {
        let runtimes = parse("node@24, pnpm@9.1.0").unwrap();
        assert_eq!(runtimes.len(), 2);
        assert_eq!(
            (runtimes[1].tool.as_str(), runtimes[1].version.as_str()),
            ("pnpm", "9.1.0")
        );
        assert!(parse("node@22, yarn").is_ok());
    }

    #[test]
    fn system_and_empty_install_nothing() {
        assert!(parse("system").unwrap().is_empty());
        assert!(parse("  ").unwrap().is_empty());
    }

    #[test]
    fn bad_values_are_rejected() {
        assert!(parse("cobol").unwrap_err().contains("Supported: node"));
        assert!(parse("node@").unwrap_err().contains("no version"));
        assert!(parse("node@22; rm -rf /").is_err());
        assert!(parse("node@20, node@22").unwrap_err().contains("twice"));
    }
}
