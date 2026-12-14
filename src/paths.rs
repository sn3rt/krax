//! Where krax keeps its sockets, logs and config.

use std::path::PathBuf;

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
    use std::path::Path;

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
