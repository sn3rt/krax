//! Non-blocking PTY with a child process (adapted from forn's `pty.rs`).

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Pixel size we report for one cell (size reports, mouse encoding).
/// Cell size in pixels until a client tells us the real one.
pub const DEFAULT_CELL: CellPx = CellPx { w: 8, h: 16 };

/// The size of one terminal cell in pixels (what `CSI 16 t` and the
/// `TIOCGWINSZ` pixel fields report, and what image sizes are measured in).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CellPx {
    pub w: u16,
    pub h: u16,
}

#[derive(Clone, Debug, Default)]
pub struct SpawnSpec {
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Set on top of the inherited environment.
    pub env: Vec<(String, String)>,
    /// What to inherit; `None` is the server's own environment.
    pub base_env: Option<Env>,
}

/// What a pane's program gets on top of krax's own variables.
#[derive(Clone, Debug, Default)]
pub struct PaneEnv {
    pub base: Option<Env>,
    /// Set for this pane alone; these win.
    pub vars: BTreeMap<String, String>,
}

impl From<Option<Env>> for PaneEnv {
    fn from(base: Option<Env>) -> Self {
        PaneEnv {
            base,
            vars: BTreeMap::new(),
        }
    }
}

/// An environment shared by the panes that inherit it.
pub type Env = Rc<Vec<(String, String)>>;

pub struct Pty {
    master: OwnedFd,
    child_pid: libc::pid_t,
    write_buf: Vec<u8>,
}

impl Pty {
    pub fn spawn(spec: &SpawnSpec, cols: u16, rows: u16, cell: CellPx) -> io::Result<Self> {
        if spec.argv.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty command"));
        }
        let mut master_fd: RawFd = -1;
        let mut slave_fd: RawFd = -1;
        let ws = winsize(cols, rows, cell);

        // SAFETY: valid pointers to stack locals; openpty allocates the pair.
        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null(),
                &ws,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        set_cloexec(master_fd)?;
        set_nonblock(master_fd)?;

        // Everything the child needs is built before fork: after fork only
        // async-signal-safe calls are made.
        let c_args: Vec<CString> = spec
            .argv
            .iter()
            .map(|a| CString::new(a.as_str()))
            .collect::<Result<_, _>>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in command"))?;
        let mut argv_ptrs: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        argv_ptrs.push(std::ptr::null());

        // execvpe would search the server's PATH, not the one the program gets.
        let c_file = spec
            .path_var()
            .and_then(|path| find_in_path(&spec.argv[0], &path))
            .and_then(|p| CString::new(p.as_os_str().as_encoded_bytes()).ok())
            .unwrap_or_else(|| c_args[0].clone());

        let c_env: Vec<CString> = build_env(spec)?;
        let mut env_ptrs: Vec<*const libc::c_char> = c_env.iter().map(|s| s.as_ptr()).collect();
        env_ptrs.push(std::ptr::null());

        let c_cwd = spec
            .cwd
            .as_ref()
            .and_then(|p| CString::new(p.as_os_str().as_encoded_bytes()).ok());

        // SAFETY: the server is single-threaded; the child only calls
        // async-signal-safe functions before exec.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let err = io::Error::last_os_error();
            unsafe {
                libc::close(master_fd);
                libc::close(slave_fd);
            }
            return Err(err);
        }

        if pid == 0 {
            unsafe {
                libc::close(master_fd);
                if libc::setsid() < 0 {
                    libc::_exit(1);
                }
                if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) < 0 {
                    libc::_exit(1);
                }
                libc::dup2(slave_fd, 0);
                libc::dup2(slave_fd, 1);
                libc::dup2(slave_fd, 2);
                if slave_fd > 2 {
                    libc::close(slave_fd);
                }
                let mut empty: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut empty);
                libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
                for sig in [
                    libc::SIGCHLD,
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTERM,
                    libc::SIGALRM,
                    libc::SIGPIPE,
                    libc::SIGTSTP,
                    libc::SIGTTIN,
                    libc::SIGTTOU,
                ] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                if let Some(ref cwd) = c_cwd
                    && libc::chdir(cwd.as_ptr()) != 0
                {
                    let home = c"/";
                    libc::chdir(home.as_ptr());
                }
                libc::execvpe(c_file.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
                // exec failed: say so on the pty so the pane shows why.
                let msg = b"krax: could not execute command\r\n";
                libc::write(1, msg.as_ptr().cast(), msg.len());
                libc::_exit(127);
            }
        }

        unsafe {
            libc::close(slave_fd);
        }
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        Ok(Self {
            master,
            child_pid: pid,
            write_buf: Vec::new(),
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.master.as_raw_fd()
    }

    pub fn pid(&self) -> libc::pid_t {
        self.child_pid
    }

    pub fn resize(&self, cols: u16, rows: u16, cell: CellPx) {
        let ws = winsize(cols, rows, cell);
        unsafe {
            libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
        }
    }

    /// Non-blocking read. `Ok(0)` means nothing available right now;
    /// `Err(UnexpectedEof)` means the slave side is gone.
    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe { libc::read(self.master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            Ok(n as usize)
        } else if n == 0 {
            Err(io::Error::new(io::ErrorKind::UnexpectedEof, "pty eof"))
        } else {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EAGAIN | libc::EINTR) => Ok(0),
                Some(libc::EIO) => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "pty closed")),
                _ => Err(err),
            }
        }
    }

    /// Queue bytes for the child and try to flush them right away.
    pub fn write(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        // Bound the queue: a child that never reads must not grow us forever.
        if self.write_buf.len() + data.len() > 16 * 1024 * 1024 {
            return;
        }
        self.write_buf.extend_from_slice(data);
        let _ = self.flush();
    }

    pub fn flush(&mut self) -> io::Result<()> {
        while !self.write_buf.is_empty() {
            let n = unsafe {
                libc::write(
                    self.master.as_raw_fd(),
                    self.write_buf.as_ptr().cast(),
                    self.write_buf.len(),
                )
            };
            if n > 0 {
                self.write_buf.drain(..n as usize);
            } else {
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::EAGAIN | libc::EINTR) => return Ok(()),
                    _ => {
                        self.write_buf.clear();
                        return Err(err);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn has_pending_write(&self) -> bool {
        !self.write_buf.is_empty()
    }

    /// Name of the foreground process (`/proc/<pgrp>/comm`), e.g. `nvim`.
    pub fn foreground_name(&self) -> Option<String> {
        let pgrp = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        let pid = if pgrp > 0 { pgrp } else { self.child_pid };
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        Some(comm.trim().to_string())
    }

    /// Current working directory of the child process.
    pub fn child_cwd(&self) -> Option<PathBuf> {
        if self.child_pid <= 0 {
            return None;
        }
        std::fs::read_link(format!("/proc/{}/cwd", self.child_pid)).ok()
    }

    /// Mark the child as reaped (after a successful `waitpid`).
    pub fn mark_reaped(&mut self) {
        self.child_pid = 0;
    }

    /// The child's exit code if it has exited (reaping it), `None` while it
    /// still runs. A child that is already gone, reaped elsewhere or never
    /// started, reads as 0.
    pub fn try_wait(&mut self) -> Option<i32> {
        if self.child_pid <= 0 {
            return Some(0);
        }
        let mut status = 0;
        let r = unsafe { libc::waitpid(self.child_pid, &mut status, libc::WNOHANG) };
        if r == 0 {
            return None;
        }
        let code = if r == self.child_pid {
            exit_code(status).unwrap_or(0)
        } else {
            0
        };
        self.child_pid = 0;
        Some(code)
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if self.child_pid > 0 {
            unsafe {
                // Hang up the whole session like a closing terminal would.
                libc::kill(-self.child_pid, libc::SIGHUP);
                libc::kill(self.child_pid, libc::SIGHUP);
                let mut status = 0;
                libc::waitpid(self.child_pid, &mut status, libc::WNOHANG);
            }
        }
    }
}

fn winsize(cols: u16, rows: u16, cell: CellPx) -> libc::winsize {
    libc::winsize {
        ws_row: rows.max(1),
        ws_col: cols.max(1),
        ws_xpixel: cols.saturating_mul(cell.w),
        ws_ypixel: rows.saturating_mul(cell.h),
    }
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn set_nonblock(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The server's environment, minus anything that would confuse a nested
/// program, plus `extra` (which wins).
impl SpawnSpec {
    /// The PATH the program will see, when it isn't the server's.
    fn path_var(&self) -> Option<String> {
        let get = |env: &[(String, String)]| {
            env.iter()
                .rfind(|(k, _)| k == "PATH")
                .map(|(_, v)| v.clone())
        };
        get(&self.env).or_else(|| self.base_env.as_ref().and_then(|e| get(e)))
    }
}

/// The executable a bare command name stands for in `path`.
fn find_in_path(cmd: &str, path: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    if cmd.contains('/') {
        return None;
    }
    path.split(':')
        .map(Path::new)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(cmd))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

fn build_env(spec: &SpawnSpec) -> io::Result<Vec<CString>> {
    let mut extra = spec.env.clone();
    if let Some(cwd) = &spec.cwd {
        extra.push(("PWD".into(), cwd.to_string_lossy().into_owned()));
    }
    // Other multiplexers' marks, and what was only true of the shell krax
    // was started from.
    let drop_keys = [
        "OLDPWD",
        "COLUMNS",
        "LINES",
        "_",
        "TMUX",
        "TMUX_PANE",
        "ZELLIJ",
        "HEXE_SESSION",
        "HEXE_PANE_API_SOCKET",
    ];
    let inherited: Vec<(String, String)> = match &spec.base_env {
        Some(env) => env.to_vec(),
        None => std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect(),
    };
    let mut vars: Vec<(String, String)> = inherited
        .into_iter()
        .filter(|(k, _)| !drop_keys.contains(&k.as_str()) && !extra.iter().any(|(ek, _)| ek == k))
        .collect();
    vars.extend(extra);
    vars.into_iter()
        .map(|(k, v)| CString::new(format!("{k}={v}")))
        .collect::<Result<_, _>>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in environment"))
}

/// Reap any exited children: `(pid, exit code)`.
pub fn reap_children() -> Vec<(libc::pid_t, i32)> {
    let mut out = Vec::new();
    loop {
        let mut status: libc::c_int = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            break;
        }
        if let Some(code) = exit_code(status) {
            out.push((pid, code));
        }
    }
    out
}

/// A `waitpid` status as a shell would report it: the exit code, or 128 plus
/// the signal that killed it.
fn exit_code(status: libc::c_int) -> Option<i32> {
    if libc::WIFEXITED(status) {
        Some(libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        Some(128 + libc::WTERMSIG(status))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn spawns_a_command_and_reads_its_output() {
        let spec = SpawnSpec {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf \"hello-$KRAX_T\"".into(),
            ],
            cwd: None,
            env: vec![("KRAX_T".into(), "krax".into())],
            base_env: None,
        };
        let pty = Pty::spawn(&spec, 80, 24, DEFAULT_CELL).unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 256];
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match pty.read(&mut buf) {
                Ok(0) => std::thread::sleep(Duration::from_millis(10)),
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
        }
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("hello-krax"), "got {text:?}");
    }

    /// The PTY closing is not the exit status being ready: `try_wait` says
    /// "not yet" rather than make up a 0, and then gives the real code.
    #[test]
    fn try_wait_gives_the_real_exit_code_not_a_guess() {
        let spec = SpawnSpec {
            argv: vec!["/bin/sh".into(), "-c".into(), "exit 7".into()],
            cwd: None,
            env: vec![],
            base_env: None,
        };
        let mut pty = Pty::spawn(&spec, 80, 24, DEFAULT_CELL).unwrap();
        let mut buf = [0u8; 256];
        let deadline = Instant::now() + Duration::from_secs(3);
        let code = loop {
            assert!(Instant::now() < deadline, "no exit status");
            // Drain to EOF first, as the server does, then ask.
            if matches!(pty.read(&mut buf), Ok(n) if n > 0) {
                continue;
            }
            match pty.try_wait() {
                Some(code) => break code,
                None => std::thread::sleep(Duration::from_millis(1)),
            }
        };
        assert_eq!(code, 7);
        assert_eq!(pty.pid(), 0, "reaped, so dropping it signals nothing");
        assert_eq!(pty.try_wait(), Some(0), "already gone reads as 0");
    }
}
