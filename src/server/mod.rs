//! The krax server: one process per `-L` name, owning every session, PTY and
//! terminal screen. A single-threaded `poll(2)` loop drives the listening
//! socket, client connections and PTYs; nothing in it blocks on a peer.

pub mod api;
pub mod color;
pub mod copymode;
pub mod dissolve;
pub mod grid;
pub mod help;
pub mod images;
pub mod input;
pub mod layout;
pub mod pty;
pub mod rain;
pub mod render;
pub mod state;
pub mod term;

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::Config;
use crate::lua::LuaHost;
use crate::proto::{
    self, ClientMsg, FrameBuf, Hello, MAX_API_REQUEST, MAX_API_RESPONSE, MAX_FIRST_FRAME,
    MAX_FRAME, ServerMsg, api_err, api_ok,
};
use layout::PaneId;
use state::{ConnId, Job, State};

/// Minimum time between frames for one client (~120 fps).
const FRAME: Duration = Duration::from_millis(8);
/// How often a dissolving float is redrawn (about 60 frames a second).
const ANIM_FRAME: Duration = Duration::from_millis(16);
const MAX_CONNECTIONS: usize = 64;
const MAX_API_CONNECTIONS: usize = 8;
const API_IDLE: Duration = Duration::from_secs(5);
/// Stop rendering for a client whose unsent output exceeds this.
const BACKLOG_LIMIT: usize = 8 * 1024 * 1024;
const STATUS_EVAL: Duration = Duration::from_millis(250);
/// How long a pane whose PTY closed waits for its program's exit status
/// before it is taken as exited cleanly (a program that closed its terminal
/// but lives on).
const HANGUP_GRACE: Duration = Duration::from_secs(2);

pub struct ServerOptions {
    pub name: String,
    pub config: Option<PathBuf>,
    pub no_plugins: bool,
    /// Print `ready` on stdout once listening, then detach stdio.
    pub daemon: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnKind {
    Pending,
    Api,
    Client(state::ClientId),
}

struct Conn {
    stream: UnixStream,
    frames: FrameBuf,
    wbuf: Vec<u8>,
    kind: ConnKind,
    last_active: Instant,
    close_after_flush: bool,
    dead: bool,
    /// Waiting for a float to exit: exempt from the idle timeout.
    waiting: bool,
}

static SIG_FD: AtomicI32 = AtomicI32::new(-1);
static TERMINATE: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(sig: libc::c_int) {
    if sig == libc::SIGTERM || sig == libc::SIGINT {
        TERMINATE.store(true, Ordering::SeqCst);
    }
    let fd = SIG_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let b = sig as u8;
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

fn install_signals() -> io::Result<RawFd> {
    let mut fds = [0 as RawFd; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    SIG_FD.store(fds[1], Ordering::SeqCst);
    unsafe {
        let handler = on_signal as *const () as libc::sighandler_t;
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler;
        sa.sa_flags = libc::SA_RESTART | libc::SA_NOCLDSTOP;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT] {
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    Ok(fds[0])
}

/// Bind the server socket, replacing a stale one.
fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        crate::paths::ensure_private(dir)?;
    }
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("a krax server is already listening on {}", path.display()),
            ));
        }
        std::fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Whether the other end of a socket runs as our user.
pub fn peer_uid_ok(stream: &UnixStream) -> bool {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    rc == 0 && cred.uid == unsafe { libc::geteuid() }
}

/// Send stdin/stdout to /dev/null and stderr to the server log.
fn detach_stdio(name: &str) {
    let log_dir = crate::paths::state_dir();
    if let Err(e) = crate::paths::ensure_private(&log_dir) {
        eprintln!("krax: no log: {e}");
    }
    let log = log_dir.join(format!("server-{name}.log"));
    unsafe {
        let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if devnull >= 0 {
            libc::dup2(devnull, 0);
            libc::dup2(devnull, 1);
            libc::close(devnull);
        }
    }
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log)
    {
        // One from an older krax may be readable by everyone.
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        unsafe {
            libc::dup2(f.as_raw_fd(), 2);
        }
    }
}

/// The server's memory holds every pane's history and environment. Keep it
/// out of crash dumps, and away from other programs' debuggers. Programs in
/// panes are not affected: exec resets this.
fn keep_memory_private() {
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0 as libc::c_ulong, 0, 0, 0);
    }
}

pub fn run(opts: ServerOptions) -> anyhow::Result<()> {
    keep_memory_private();
    let socket_path = crate::paths::socket_path(&opts.name);
    let state = Rc::new(RefCell::new(State::new(
        Config::default(),
        opts.name.clone(),
        socket_path.clone(),
    )));
    let (lua, config) = LuaHost::load(
        Rc::clone(&state),
        opts.config.as_deref(),
        opts.no_plugins,
        Some(&socket_path),
    )
    .map_err(anyhow::Error::msg)?;
    state.borrow_mut().config = config;
    let listener = bind(&socket_path)?;
    let sig_read = install_signals()?;

    if opts.daemon {
        println!("ready");
        let _ = io::stdout().flush();
        detach_stdio(&opts.name);
    }
    eprintln!(
        "krax server '{}' (pid {}) listening on {}",
        opts.name,
        std::process::id(),
        socket_path.display()
    );

    let mut server = Server {
        state,
        lua,
        listener,
        socket_path: socket_path.clone(),
        conns: HashMap::new(),
        next_conn: 1,
        sig_read,
        started: Instant::now(),
        last_render: Instant::now() - FRAME,
        last_status: Instant::now(),
        last_status_eval: HashMap::new(),
    };
    server.run_loop();
    let _ = std::fs::remove_file(&socket_path);
    eprintln!("krax server '{}' exiting", opts.name);
    Ok(())
}

struct Server {
    state: Rc<RefCell<State>>,
    lua: LuaHost,
    listener: UnixListener,
    socket_path: PathBuf,
    conns: HashMap<ConnId, Conn>,
    next_conn: ConnId,
    sig_read: RawFd,
    started: Instant,
    last_render: Instant,
    last_status: Instant,
    last_status_eval: HashMap<state::ClientId, Instant>,
}

#[derive(Clone, Copy)]
enum Slot {
    Listener,
    Signal,
    Conn(ConnId),
    Pane(PaneId),
}

impl Server {
    fn run_loop(&mut self) {
        // Warnings from loading the config are shown to the first client.
        let mut pending_warnings: Vec<String> = self.lua.warnings.clone();
        loop {
            let (mut pfds, slots) = self.poll_set();
            let timeout = self.poll_timeout();
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINTR) {
                    eprintln!("krax: poll failed: {err}");
                    break;
                }
            }
            for (pfd, slot) in pfds.iter().zip(slots.iter()) {
                if pfd.revents == 0 {
                    continue;
                }
                match *slot {
                    Slot::Listener => self.accept(),
                    Slot::Signal => self.drain_signals(),
                    Slot::Conn(id) => self.conn_ready(id, pfd.revents),
                    Slot::Pane(id) => self.pane_ready(id, pfd.revents),
                }
            }
            self.reap_hung_up();
            self.run_jobs();
            self.deliver();
            if !pending_warnings.is_empty() && !self.state.borrow().clients.is_empty() {
                let mut st = self.state.borrow_mut();
                let cids: Vec<_> = st.clients.keys().copied().collect();
                let msg = format!("config: {}", pending_warnings.join("; "));
                for c in cids {
                    st.set_message(c, msg.clone());
                }
                pending_warnings.clear();
            }
            if self.last_status.elapsed()
                >= Duration::from_millis(self.state.borrow().config.status.interval_ms)
            {
                self.last_status = Instant::now();
                self.last_status_eval.clear();
                let mut st = self.state.borrow_mut();
                st.refresh_names();
                st.dirty = true;
            }
            {
                let mut st = self.state.borrow_mut();
                if st.tick_animations(Instant::now()) && self.last_render.elapsed() >= ANIM_FRAME {
                    st.dirty = true;
                }
            }
            {
                // A batched redraw that never got finished.
                let mut st = self.state.borrow_mut();
                if st.hold_left().is_some_and(|left| left.is_zero()) {
                    st.dirty = true;
                }
            }
            if self.state.borrow().dirty && self.last_render.elapsed() >= FRAME {
                self.render();
            }
            self.expire_conns();
            self.flush_conns();

            if TERMINATE.load(Ordering::SeqCst) {
                self.state.borrow_mut().quit = true;
            }
            let (quit, empty, had) = {
                let st = self.state.borrow();
                (st.quit, st.sessions.is_empty(), st.had_session)
            };
            let idle_start = empty
                && !had
                && self.started.elapsed() > Duration::from_secs(10)
                && self.conns.is_empty();
            if quit || (empty && had) || idle_start {
                self.shutdown();
                break;
            }
        }
    }

    fn poll_set(&self) -> (Vec<libc::pollfd>, Vec<Slot>) {
        let mut pfds = Vec::new();
        let mut slots = Vec::new();
        let mut push = |fd: RawFd, events: i16, slot: Slot| {
            pfds.push(libc::pollfd {
                fd,
                events,
                revents: 0,
            });
            slots.push(slot);
        };
        push(self.listener.as_raw_fd(), libc::POLLIN, Slot::Listener);
        push(self.sig_read, libc::POLLIN, Slot::Signal);
        for (id, c) in &self.conns {
            let mut ev = libc::POLLIN;
            if !c.wbuf.is_empty() {
                ev |= libc::POLLOUT;
            }
            push(c.stream.as_raw_fd(), ev, Slot::Conn(*id));
        }
        let st = self.state.borrow();
        for (id, p) in &st.panes {
            // A closed PTY polls as hung up forever: don't spin on it.
            if p.exited.is_some() || p.hung_up.is_some() {
                continue;
            }
            let mut ev = libc::POLLIN;
            if p.pty.has_pending_write() {
                ev |= libc::POLLOUT;
            }
            push(p.pty.raw_fd(), ev, Slot::Pane(*id));
        }
        (pfds, slots)
    }

    fn poll_timeout(&self) -> i32 {
        let st = self.state.borrow();
        let status = Duration::from_millis(st.config.status.interval_ms)
            .saturating_sub(self.last_status.elapsed());
        let mut t = status.min(Duration::from_secs(1));
        if st.dirty {
            t = t.min(FRAME.saturating_sub(self.last_render.elapsed()));
        }
        if st.animating() {
            t = t.min(ANIM_FRAME.saturating_sub(self.last_render.elapsed()));
        }
        if let Some(left) = st
            .panes
            .values()
            .filter_map(|p| p.hung_up)
            .map(|at| HANGUP_GRACE.saturating_sub(at.elapsed()))
            .min()
        {
            t = t.min(left);
        }
        if let Some(left) = st.hold_left() {
            t = t.min(left);
        }
        // Wake for message expiry and API idle checks.
        t.as_millis().min(1000) as i32
    }

    fn accept(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if self.conns.len() >= MAX_CONNECTIONS || !peer_uid_ok(&stream) {
                        continue;
                    }
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let id = self.next_conn;
                    self.next_conn += 1;
                    self.conns.insert(
                        id,
                        Conn {
                            stream,
                            frames: FrameBuf::default(),
                            wbuf: Vec::new(),
                            kind: ConnKind::Pending,
                            last_active: Instant::now(),
                            close_after_flush: false,
                            dead: false,
                            waiting: false,
                        },
                    );
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    fn drain_signals(&mut self) {
        let mut buf = [0u8; 64];
        let mut chld = false;
        loop {
            let n = unsafe { libc::read(self.sig_read, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            if buf[..n as usize].contains(&(libc::SIGCHLD as u8)) {
                chld = true;
            }
        }
        if chld {
            self.reap();
        }
    }

    fn reap(&mut self) {
        for (pid, code) in pty::reap_children() {
            let pane = {
                let st = self.state.borrow();
                st.panes
                    .iter()
                    .find(|(_, p)| p.pty.pid() == pid)
                    .map(|(id, _)| *id)
            };
            if let Some(id) = pane {
                // Show whatever the program printed last before it goes.
                self.read_pane(id);
                let mut st = self.state.borrow_mut();
                if let Some(p) = st.panes.get_mut(&id) {
                    p.pty.mark_reaped();
                }
                st.pane_exited(id, code);
            }
        }
    }

    /// Read what a pane has written. Returns false at EOF.
    fn read_pane(&mut self, id: PaneId) -> bool {
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0usize;
        loop {
            let r = {
                let st = self.state.borrow();
                match st.panes.get(&id) {
                    Some(p) => p.pty.read(&mut buf),
                    None => return false,
                }
            };
            match r {
                Ok(0) => return true,
                Ok(n) => {
                    self.state.borrow_mut().pane_output(id, &buf[..n]);
                    total += n;
                    // Be fair to other panes and clients.
                    if total >= 512 * 1024 {
                        return true;
                    }
                }
                Err(_) => return false,
            }
        }
    }

    fn pane_ready(&mut self, id: PaneId, revents: i16) {
        if revents & libc::POLLOUT != 0
            && let Some(p) = self.state.borrow_mut().panes.get_mut(&id)
        {
            let _ = p.pty.flush();
        }
        if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 && !self.read_pane(id) {
            // The PTY closed: the program is on its way out. But the kernel
            // closes a process's files before it can be reaped, so its exit
            // status may not be there yet. Then stop polling the dead PTY and
            // let SIGCHLD bring the real code (`reap`), rather than report 0
            // and lose it, which is what `float --wait` passes on.
            let mut st = self.state.borrow_mut();
            let Some(p) = st.panes.get_mut(&id) else {
                return;
            };
            match p.pty.try_wait() {
                Some(code) => st.pane_exited(id, code),
                None => {
                    p.hung_up.get_or_insert_with(Instant::now);
                }
            }
        }
    }

    /// Panes whose PTY closed but whose program never showed up in `reap`
    /// within `HANGUP_GRACE`: it closed its terminal and lives on, so the pane
    /// goes as if it had exited cleanly (dropping it hangs the program up).
    fn reap_hung_up(&mut self) {
        let mut st = self.state.borrow_mut();
        let due: Vec<PaneId> = st
            .panes
            .iter()
            .filter(|(_, p)| p.hung_up.is_some_and(|t| t.elapsed() >= HANGUP_GRACE))
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            let code = st
                .panes
                .get_mut(&id)
                .and_then(|p| p.pty.try_wait())
                .unwrap_or(0);
            st.pane_exited(id, code);
        }
    }

    fn conn_ready(&mut self, id: ConnId, revents: i16) {
        if revents & libc::POLLOUT != 0 {
            self.flush_conn(id);
        }
        if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
            return;
        }
        let mut frames = Vec::new();
        {
            let Some(c) = self.conns.get_mut(&id) else {
                return;
            };
            let mut buf = [0u8; 16 * 1024];
            loop {
                match c.stream.read(&mut buf) {
                    Ok(0) => {
                        c.dead = true;
                        break;
                    }
                    Ok(n) => {
                        c.frames.push(&buf[..n]);
                        c.last_active = Instant::now();
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        c.dead = true;
                        break;
                    }
                }
            }
            let limit = match c.kind {
                ConnKind::Client(_) => MAX_FRAME,
                ConnKind::Pending => MAX_FIRST_FRAME,
                ConnKind::Api => MAX_API_REQUEST,
            };
            loop {
                match c.frames.next(limit) {
                    Ok(Some(f)) => frames.push(f),
                    Ok(None) => break,
                    Err(_) => {
                        c.dead = true;
                        break;
                    }
                }
            }
        }
        for f in frames {
            self.handle_frame(id, &f);
            // Let Lua-bound keys run in order with the keys around them.
            self.run_jobs();
        }
    }

    fn handle_frame(&mut self, id: ConnId, body: &[u8]) {
        let Some(kind) = self.conns.get(&id).map(|c| c.kind) else {
            return;
        };
        match kind {
            ConnKind::Client(cid) => match proto::decode_msg::<ClientMsg>(body) {
                Ok(msg) => self.state.borrow_mut().client_msg(cid, msg),
                Err(_) => self.kill_conn(id),
            },
            ConnKind::Api => match serde_json::from_slice::<Value>(body) {
                Ok(req) => self.handle_api(id, req),
                Err(e) => self.reply(id, api_err(format!("bad request: {e}"))),
            },
            ConnKind::Pending => {
                let req: Value = match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(e) => {
                        self.reply(id, api_err(format!("bad request: {e}")));
                        self.close_after_flush(id);
                        return;
                    }
                };
                if let Some(hello) = req.get("attach") {
                    let hello: Hello = match serde_json::from_value(hello.clone()) {
                        Ok(h) => h,
                        Err(e) => {
                            self.send_msg(
                                id,
                                &ServerMsg::Exit {
                                    message: format!("krax: bad hello ({e}); is the server a different version? try `krax kill-server`"),
                                    code: 1,
                                },
                            );
                            return;
                        }
                    };
                    let result = self.state.borrow_mut().attach(id, hello);
                    match result {
                        Ok(cid) => {
                            if let Some(c) = self.conns.get_mut(&id) {
                                c.kind = ConnKind::Client(cid);
                            }
                        }
                        Err(e) => self.send_msg(
                            id,
                            &ServerMsg::Exit {
                                message: format!("krax: {e}"),
                                code: 1,
                            },
                        ),
                    }
                } else {
                    let api_count = self
                        .conns
                        .values()
                        .filter(|c| c.kind == ConnKind::Api)
                        .count();
                    if api_count >= MAX_API_CONNECTIONS {
                        self.reply(id, api_err("too many API connections"));
                        self.close_after_flush(id);
                        return;
                    }
                    if let Some(c) = self.conns.get_mut(&id) {
                        c.kind = ConnKind::Api;
                    }
                    self.handle_api(id, req);
                }
            }
        }
    }

    fn handle_api(&mut self, id: ConnId, req: Value) {
        if let Err(e) = proto::check_json_depth(&req, 0) {
            self.reply(id, api_err(e));
            return;
        }
        let Some(verb) = req.get("call").and_then(Value::as_str).map(str::to_string) else {
            self.reply(id, api_err("request needs a \"call\""));
            return;
        };
        let args: Vec<Value> = match (req.get("args"), req.get("arg")) {
            (Some(Value::Array(a)), _) => a.clone(),
            (_, Some(v)) => vec![v.clone()],
            _ => Vec::new(),
        };
        // A caller inside a pane names it, so "current" means its session.
        let ctx_session = req
            .get("ctx")
            .and_then(|c| c.get("pane"))
            .and_then(|p| {
                p.as_u64()
                    .or_else(|| p.as_str().and_then(|s| s.parse().ok()))
            })
            .and_then(|p| self.state.borrow().locate(p as PaneId).map(|(sid, _)| sid));
        self.state.borrow_mut().ctx_session = ctx_session;

        let reply = if api::CONTROL_VERBS.contains(&verb.as_str()) {
            let r = self.state.borrow_mut().control(&verb, &args, id);
            match r {
                Ok(Some(values)) => Some(api_ok(values)),
                Ok(None) => {
                    if let Some(c) = self.conns.get_mut(&id) {
                        c.waiting = true;
                    }
                    None
                }
                Err(e) => Some(api_err(e)),
            }
        } else {
            Some(match self.lua.call_live(&verb, &args) {
                Ok(values) => api_ok(values),
                Err(e) => api_err(e),
            })
        };
        self.state.borrow_mut().ctx_session = None;
        if let Some(r) = reply {
            self.reply(id, r);
        }
    }

    fn reply(&mut self, id: ConnId, v: Value) {
        let mut body = serde_json::to_vec(&v).unwrap_or_default();
        if body.len() > MAX_API_RESPONSE {
            body = serde_json::to_vec(&api_err("response too large")).unwrap_or_default();
        }
        if let Some(c) = self.conns.get_mut(&id) {
            c.wbuf.extend_from_slice(&proto::encode_frame(&body));
        }
        self.flush_conn(id);
    }

    fn send_msg(&mut self, id: ConnId, msg: &ServerMsg) {
        let exit = matches!(msg, ServerMsg::Exit { .. });
        if let Some(c) = self.conns.get_mut(&id) {
            c.wbuf
                .extend_from_slice(&proto::encode_frame(&proto::encode_msg(msg)));
            if exit {
                c.close_after_flush = true;
            }
        }
        self.flush_conn(id);
    }

    fn close_after_flush(&mut self, id: ConnId) {
        if let Some(c) = self.conns.get_mut(&id) {
            c.close_after_flush = true;
        }
    }

    fn kill_conn(&mut self, id: ConnId) {
        if let Some(c) = self.conns.get_mut(&id) {
            c.dead = true;
        }
    }

    /// Run queued Lua work (key callbacks, events, reloads) with no borrow held.
    fn run_jobs(&mut self) {
        for _ in 0..16 {
            let jobs = std::mem::take(&mut self.state.borrow_mut().jobs);
            if jobs.is_empty() {
                return;
            }
            for job in jobs {
                match job {
                    Job::Key { client, index } => self.lua.run_key(client, index),
                    Job::Event { name, payload } => self.lua.fire(name, &payload),
                    Job::Reload { client } => self.reload(client),
                }
            }
        }
    }

    fn reload(&mut self, client: Option<state::ClientId>) {
        match self.lua.reload(Some(&self.socket_path)) {
            Ok((lua, config)) => {
                let warnings = lua.warnings.clone();
                self.lua = lua;
                let mouse = config.mouse;
                let mut st = self.state.borrow_mut();
                st.config = config;
                let msgs: Vec<_> = st
                    .clients
                    .values()
                    .map(|c| (c.conn, ServerMsg::Mouse(mouse)))
                    .collect();
                st.outbox.extend(msgs);
                let sids: Vec<_> = st.sessions.iter().map(|s| s.id).collect();
                for sid in sids {
                    st.resize_session(sid);
                }
                for c in st.clients.values_mut() {
                    c.prev = None;
                }
                if let Some(cid) = client {
                    let msg = if warnings.is_empty() {
                        "config reloaded".to_string()
                    } else {
                        format!("config reloaded: {}", warnings.join("; "))
                    };
                    st.set_message(cid, msg);
                }
                self.last_status_eval.clear();
            }
            Err(e) => {
                eprintln!("krax: reload failed: {e}");
                if let Some(cid) = client {
                    let first = e.lines().take(2).collect::<Vec<_>>().join(" ");
                    self.state
                        .borrow_mut()
                        .set_message(cid, format!("reload failed: {first}"));
                }
            }
        }
    }

    /// Move queued messages and replies onto their connections.
    fn deliver(&mut self) {
        let (outbox, replies) = {
            let mut st = self.state.borrow_mut();
            (
                std::mem::take(&mut st.outbox),
                std::mem::take(&mut st.api_replies),
            )
        };
        for (conn, msg) in outbox {
            self.send_msg(conn, &msg);
        }
        for (conn, v) in replies {
            if let Some(c) = self.conns.get_mut(&conn) {
                c.waiting = false;
            }
            self.reply(conn, v);
        }
    }

    fn render(&mut self) {
        self.last_render = Instant::now();
        let (cids, has_status_fn) = {
            let mut st = self.state.borrow_mut();
            st.refresh_panes();
            st.dirty = false;
            let s = &st.config.status;
            (
                st.clients
                    .values()
                    .map(|c| (c.id, c.conn))
                    .collect::<Vec<_>>(),
                s.enabled && s.has_lua_fns(),
            )
        };
        for (cid, conn) in cids {
            let backlog = self.conns.get(&conn).map(|c| c.wbuf.len()).unwrap_or(0);
            if backlog > BACKLOG_LIMIT {
                // The client is behind: render again once it catches up.
                self.state.borrow_mut().dirty = true;
                continue;
            }
            let sig_changed = has_status_fn && {
                let st = self.state.borrow();
                st.clients
                    .get(&cid)
                    .is_some_and(|c| c.status.sig != st.status_sig(cid))
            };
            if has_status_fn
                && (sig_changed
                    || self
                        .last_status_eval
                        .get(&cid)
                        .is_none_or(|t| t.elapsed() >= STATUS_EVAL))
            {
                self.last_status_eval.insert(cid, Instant::now());
                let snap = self.lua.render_status(cid);
                if let Some(c) = self.state.borrow_mut().clients.get_mut(&cid) {
                    c.status = snap;
                }
            }
            let out = self.state.borrow_mut().render_client(cid);
            if let Some(bytes) = out {
                self.send_msg(conn, &ServerMsg::Output(bytes));
            }
        }
        // Status functions may have queued jobs (live calls never do, but be safe).
        self.run_jobs();
        self.deliver();
    }

    fn flush_conn(&mut self, id: ConnId) {
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        while !c.wbuf.is_empty() {
            match c.stream.write(&c.wbuf) {
                Ok(0) => {
                    c.dead = true;
                    return;
                }
                Ok(n) => {
                    c.wbuf.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    c.dead = true;
                    return;
                }
            }
        }
        if c.close_after_flush {
            c.dead = true;
        }
    }

    fn flush_conns(&mut self) {
        let ids: Vec<ConnId> = self.conns.keys().copied().collect();
        for id in ids {
            self.flush_conn(id);
        }
        let dead: Vec<(ConnId, ConnKind)> = self
            .conns
            .iter()
            .filter(|(_, c)| c.dead)
            .map(|(id, c)| (*id, c.kind))
            .collect();
        for (id, kind) in dead {
            self.conns.remove(&id);
            if let ConnKind::Client(cid) = kind {
                self.last_status_eval.remove(&cid);
                let mut st = self.state.borrow_mut();
                if st.clients.contains_key(&cid) {
                    st.client_gone(cid);
                }
            }
        }
        if !self.state.borrow().jobs.is_empty() {
            self.run_jobs();
        }
    }

    fn expire_conns(&mut self) {
        for c in self.conns.values_mut() {
            let idle = c.last_active.elapsed() > API_IDLE && c.wbuf.is_empty();
            if matches!(c.kind, ConnKind::Pending | ConnKind::Api) && idle && !c.waiting {
                c.dead = true;
            }
        }
    }

    fn shutdown(&mut self) {
        self.deliver();
        // Best effort: get the goodbye messages out before closing.
        for c in self.conns.values_mut() {
            let _ = c.stream.set_nonblocking(false);
            let _ = c.stream.set_write_timeout(Some(Duration::from_millis(200)));
            let _ = c.stream.write_all(&c.wbuf);
        }
        let _ = json!(null);
    }
}
