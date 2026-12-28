//! Where published builds of merkeb are downloaded from.

use anyhow::{Result, bail};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_RELEASES: &str = "https://github.com/Yeabsirashimelis/merkeb/releases";

/// Base URL of the releases. `MERKEB_RELEASES_URL` points it at a mirror.
pub fn base() -> String {
    std::env::var("MERKEB_RELEASES_URL")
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
        other => bail!("merkeb has no build for the operating system '{other}'"),
    };
    let arch = match arch.to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" => "x86_64",
        "aarch64" | "arm64" => "aarch64",
        other => bail!("merkeb has no build for the processor type '{other}'"),
    };
    if os == "windows" && arch != "x86_64" {
        bail!("merkeb has no build for Windows on {arch}");
    }
    Ok(format!("merkeb-{os}-{arch}.tar.gz"))
}

/// The archive that matches this CLI's own version.
pub fn versioned_url(asset: &str) -> String {
    format!("{}/download/v{VERSION}/{asset}", base())
}

/// A file of the release of one version.
pub fn release_url(version: &str, file: &str) -> String {
    format!(
        "{}/download/v{}/{file}",
        base(),
        version.trim_start_matches('v')
    )
}

/// The checksum a `.sha256` file gives: its first word, when that is one.
pub fn checksum_in(text: &str) -> Option<String> {
    let word = text.split_whitespace().next()?.to_ascii_lowercase();
    (word.len() == 64 && word.chars().all(|c| c.is_ascii_hexdigit())).then_some(word)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn numbers(version: &str) -> Vec<u64> {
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

/// Whether `candidate` is a newer major or minor version than `current`.
/// Patch versions of one minor version work with each other.
pub fn minor_is_newer(candidate: &str, current: &str) -> bool {
    let (mut a, mut b) = (numbers(candidate), numbers(current));
    a.truncate(2);
    b.truncate(2);
    a > b
}

/// A file of the newest release.
pub fn latest_url(file: &str) -> String {
    format!("{}/latest/download/{file}", base())
}

/// Whether version `candidate` is newer than `current` ("1.2.3", optional "v").
pub fn is_newer(candidate: &str, current: &str) -> bool {
    numbers(candidate) > numbers(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_names_cover_uname_and_rust_spellings() {
        assert_eq!(
            asset_name("Linux", "x86_64").unwrap(),
            "merkeb-linux-x86_64.tar.gz"
        );
        assert_eq!(
            asset_name("linux", "aarch64").unwrap(),
            "merkeb-linux-aarch64.tar.gz"
        );
        assert_eq!(
            asset_name("Darwin", "arm64").unwrap(),
            "merkeb-macos-aarch64.tar.gz"
        );
        assert_eq!(
            asset_name("macos", "x86_64").unwrap(),
            "merkeb-macos-x86_64.tar.gz"
        );
        assert_eq!(
            asset_name("windows", "x86_64").unwrap(),
            "merkeb-windows-x86_64.tar.gz"
        );
        assert!(asset_name("freebsd", "x86_64").is_err());
        assert!(asset_name("linux", "riscv64").is_err());
        assert!(asset_name("windows", "aarch64").is_err());
    }

    #[test]
    fn checksums_are_read_from_what_sha256sum_writes() {
        let sum = "4BA1a08cfa6c20c46edae20cbd8ab0614ba1a08cfa6c20c46edae20cbd8ab061";
        assert_eq!(
            checksum_in(&format!("{sum}  merkeb-linux-x86_64.tar.gz\n")).unwrap(),
            sum.to_ascii_lowercase()
        );
        assert!(checksum_in("<html>not found</html>").is_none());
        assert!(checksum_in("").is_none());
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn patch_versions_are_not_a_difference_that_matters() {
        assert!(minor_is_newer("1.2.0", "1.1.9"));
        assert!(minor_is_newer("2.0.0", "1.9.0"));
        assert!(!minor_is_newer("1.2.5", "1.2.0"));
        assert!(!minor_is_newer("1.1.0", "1.2.0"));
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
