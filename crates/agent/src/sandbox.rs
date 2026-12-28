//! Keeps apps apart from each other and from merkeb itself.
//!
//! When the agent runs as root on Linux, every app gets a system user of its
//! own. Its files belong to that user and nothing else on the server does, so
//! an app can read neither merkeb's keys nor another app's code, secrets or
//! data. Without root (a development machine, Windows) apps run as the user
//! the agent runs as, exactly as a program started by hand would.

use anyhow::{Context, Result, bail};
use std::path::Path;
use uuid::Uuid;

/// A system user an app runs as.
#[derive(Debug, Clone, PartialEq)]
pub struct Identity {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
}

/// Whether the agent has the rights to run apps as users of their own.
pub fn privileged() -> bool {
    #[cfg(target_os = "linux")]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// The user name of an app: stable, unique, and within the 32 characters
/// Linux allows.
pub fn user_name(app_id: Uuid) -> String {
    format!("mkb-{}", &app_id.simple().to_string()[..16])
}

/// Look a user up by name.
#[cfg(unix)]
pub fn lookup(name: &str) -> Option<Identity> {
    let c_name = std::ffi::CString::new(name).ok()?;
    let mut record: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buffer = vec![0u8; 16 * 1024];
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    let code = unsafe {
        libc::getpwnam_r(
            c_name.as_ptr(),
            &mut record,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut found,
        )
    };
    if code != 0 || found.is_null() {
        return None;
    }
    Some(Identity {
        name: name.to_string(),
        uid: record.pw_uid,
        gid: record.pw_gid,
    })
}

#[cfg(not(unix))]
pub fn lookup(_name: &str) -> Option<Identity> {
    None
}

/// Whether `path` belongs to the user `uid`.
pub fn owned_by(path: &Path, uid: u32) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).is_ok_and(|meta| meta.uid() == uid)
    }
    #[cfg(not(unix))]
    {
        let _ = (path, uid);
        true
    }
}

/// The user of `app_id`, created the first time it is asked for.
pub async fn ensure_user(app_id: Uuid, home: &Path) -> Result<Identity> {
    let name = user_name(app_id);
    if let Some(identity) = lookup(&name) {
        return Ok(identity);
    }
    let output = tokio::process::Command::new("useradd")
        .args(["--system", "--user-group", "--no-create-home", "--home-dir"])
        .arg(home)
        .args(["--shell", "/usr/sbin/nologin", &name])
        .output()
        .await
        .context("could not run useradd")?;
    if !output.status.success() && lookup(&name).is_none() {
        bail!(
            "could not create the user {name}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    lookup(&name).with_context(|| format!("the user {name} was created but cannot be found"))
}

/// Remove the user of an app that is gone.
pub async fn remove_user(app_id: Uuid) {
    let name = user_name(app_id);
    if lookup(&name).is_some() {
        let _ = tokio::process::Command::new("userdel")
            .arg(&name)
            .output()
            .await;
    }
}

/// Give `path` and everything below it to `owner`. Symbolic links are
/// changed themselves and never followed, so a link planted in a release
/// cannot hand over a file outside it.
#[cfg(unix)]
pub fn give(path: &Path, owner: &Identity) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::other("path contains a NUL byte"))?;
    if unsafe { libc::lchown(c_path.as_ptr(), owner.uid, owner.gid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let meta = std::fs::symlink_metadata(path)?;
    if meta.is_dir() {
        for entry in std::fs::read_dir(path)? {
            give(&entry?.path(), owner)?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn give(_path: &Path, _owner: &Identity) -> std::io::Result<()> {
    Ok(())
}

/// Set the owner and mode of one path, without touching what is below it.
#[cfg(unix)]
pub fn set(path: &Path, uid: u32, gid: u32, mode: u32) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::other("path contains a NUL byte"))?;
    if unsafe { libc::chown(c_path.as_ptr(), uid, gid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
pub fn set(_path: &Path, _uid: u32, _gid: u32, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

/// Write a file only its owner can read, from the first byte on.
pub fn write_private(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let partial = path.with_extension("partial");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&partial)?;
    file.write_all(content)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&partial, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_names_are_stable_and_short_enough() {
        let id = Uuid::parse_str("08d6d035-42a5-443e-88c7-522a739cd572").unwrap();
        assert_eq!(user_name(id), "mkb-08d6d03542a5443e");
        assert!(user_name(Uuid::new_v4()).len() <= 32);
    }

    #[test]
    fn private_files_replace_what_was_there() {
        let dir = std::env::temp_dir().join(format!("merkeb-sandbox-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        write_private(&path, b"one").unwrap();
        write_private(&path, b"two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
