//! Where published builds of oxide-paas are downloaded from.

use anyhow::{Result, bail};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_RELEASES: &str = "https://github.com/Yeabsirashimelis/oxide-paas/releases";

/// Base URL of the releases. `PAAS_RELEASES_URL` points it at a mirror.
pub fn base() -> String {
    std::env::var("PAAS_RELEASES_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASES.to_string())
        .trim_end_matches('/')
        .to_string()
}

/// Name of the archive for a platform, from `uname`-style or Rust-style names.
pub fn asset_name(os: &str, arch: &str) -> Result<String> {
    let os = match os.to_ascii_lowercase().as_str() {
        "linux" => "linux",
        "darwin" | "macos" => "macos",
        "windows" => "windows",
        other => bail!("oxide-paas has no build for the operating system '{other}'"),
    };
    let arch = match arch.to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" => "x86_64",
        "aarch64" | "arm64" => "aarch64",
        other => bail!("oxide-paas has no build for the processor type '{other}'"),
    };
    if os == "windows" && arch != "x86_64" {
        bail!("oxide-paas has no build for Windows on {arch}");
    }
    Ok(format!("oxide-paas-{os}-{arch}.tar.gz"))
}

/// The archive that matches this CLI's own version.
pub fn versioned_url(asset: &str) -> String {
    format!("{}/download/v{VERSION}/{asset}", base())
}

/// A file of the newest release.
pub fn latest_url(file: &str) -> String {
    format!("{}/latest/download/{file}", base())
}

/// Whether version `candidate` is newer than `current` ("1.2.3", optional "v").
pub fn is_newer(candidate: &str, current: &str) -> bool {
    fn parts(version: &str) -> Vec<u64> {
        version
            .trim()
            .trim_start_matches('v')
            .split('.')
            .map(|part| {
                part.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0)
            })
            .collect()
    }
    parts(candidate) > parts(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_names_cover_uname_and_rust_spellings() {
        assert_eq!(
            asset_name("Linux", "x86_64").unwrap(),
            "oxide-paas-linux-x86_64.tar.gz"
        );
        assert_eq!(
            asset_name("linux", "aarch64").unwrap(),
            "oxide-paas-linux-aarch64.tar.gz"
        );
        assert_eq!(
            asset_name("Darwin", "arm64").unwrap(),
            "oxide-paas-macos-aarch64.tar.gz"
        );
        assert_eq!(
            asset_name("macos", "x86_64").unwrap(),
            "oxide-paas-macos-x86_64.tar.gz"
        );
        assert_eq!(
            asset_name("windows", "x86_64").unwrap(),
            "oxide-paas-windows-x86_64.tar.gz"
        );
        assert!(asset_name("freebsd", "x86_64").is_err());
        assert!(asset_name("linux", "riscv64").is_err());
        assert!(asset_name("windows", "aarch64").is_err());
    }

    #[test]
    fn versions_compare_numerically() {
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("v1.0.0", "0.9.12"));
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(is_newer("1.0.1\n", "1.0.0"));
    }
}
