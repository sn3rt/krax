//! Where krax keeps its sockets, logs and config.

use std::fs::{DirBuilder, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// `$XDG_RUNTIME_DIR/krax`, or `/tmp/krax-<uid>` when no runtime dir is set.
pub fn runtime_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("krax");
    }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/krax-{uid}"))
}

/// Whether only we can put things in `dir`. In `/tmp` anyone may have made it
/// before us, with a server of their own waiting inside.
pub fn check_private(dir: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(dir)?;
    let problem = if !meta.is_dir() {
        "is not a directory"
    } else if meta.uid() != unsafe { libc::geteuid() } {
        "belongs to another user"
    } else if meta.mode() & 0o022 != 0 {
        "can be written to by other users"
    } else {
        return Ok(());
    };
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("not using {}: it {problem}", dir.display()),
    ))
}

/// Make `dir` if it is not there, for us alone, and refuse one that is not
/// ours.
pub fn ensure_private(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    check_private(dir)?;
    std::fs::set_permissions(dir, Permissions::from_mode(0o700))
}

/// The server socket for a named server (`krax -L <name>`).
pub fn socket_path(server: &str) -> PathBuf {
    runtime_dir().join(format!("{server}.sock"))
}

/// `$XDG_STATE_HOME/krax` (server logs).
pub fn state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_STATE_HOME")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("krax");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".local/state/krax");
    }
    runtime_dir()
}

/// Turn a directory into a session name: its basename, with characters that
/// would be awkward on a command line replaced.
pub fn session_name_for_dir(dir: &std::path::Path) -> String {
    let base = dir
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "root".to_string());
    sanitize_name(&base)
}

pub fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "main".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_directory_of_our_own_is_private() {
        let root = std::env::temp_dir().join(format!("krax-paths-test-{}", std::process::id()));
        let dir = root.join("a/b");
        ensure_private(&dir).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);

        // Readable by others is put right, writable is not to be trusted.
        std::fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        ensure_private(&dir).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        std::fs::set_permissions(&dir, Permissions::from_mode(0o777)).unwrap();
        assert!(ensure_private(&dir).is_err());

        let link = root.join("link");
        std::os::unix::fs::symlink(root.join("a"), &link).unwrap();
        assert!(ensure_private(&link).is_err());
        if unsafe { libc::geteuid() } != 0 {
            let err = check_private(Path::new("/")).unwrap_err().to_string();
            assert!(err.contains("another user"), "{err}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn session_names_come_from_the_directory_basename() {
        assert_eq!(
            session_name_for_dir(Path::new("/home/me/Projects/krax")),
            "krax"
        );
        assert_eq!(
            session_name_for_dir(Path::new("/home/me/my.dotfiles")),
            "my_dotfiles"
        );
        assert_eq!(session_name_for_dir(Path::new("/")), "root");
    }
}
