//! The thin client: start the server if needed, put the terminal in raw
//! mode, forward input events, and print the frames the server sends.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, bail};
use crossterm::event::{self, Event, KeyEventKind, KeyModifiers, MouseEventKind};
use crossterm::terminal;
use serde_json::{Value, json};

use crate::keys::{KeyCode, KeyEvent, KeyKind, Mods};
use crate::proto::{
    self, AttachTarget, ClientMsg, Hello, MAX_API_RESPONSE, MAX_FRAME, MouseButton, MouseEvent,
    MouseKind, PROTOCOL_VERSION, ServerMsg,
};

/// How to start a server when none is running.
#[derive(Clone, Debug, Default)]
pub struct SpawnOpts {
    pub config: Option<PathBuf>,
    pub no_plugins: bool,
}

/// Connect to the server's socket, starting the server first if nothing is
/// listening (and `spawn` allows it).
pub fn connect(server: &str, spawn: Option<&SpawnOpts>) -> anyhow::Result<UnixStream> {
    let path = crate::paths::socket_path(server);
    if let Ok(s) = UnixStream::connect(&path) {
        return Ok(s);
    }
    let Some(opts) = spawn else {
        bail!("no krax server running (socket {})", path.display());
    };
    start_server(server, opts)?;
    UnixStream::connect(&path)
        .with_context(|| format!("server started but {} is not accepting", path.display()))
}

fn start_server(server: &str, opts: &SpawnOpts) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("cannot find the krax executable")?;
    let mut cmd = Command::new(exe);
    cmd.arg("-L").arg(server).arg("server").arg("--daemon");
    if let Some(c) = &opts.config {
        cmd.arg("--config").arg(c);
    }
    if opts.no_plugins {
        cmd.arg("--no-plugins");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A new session: the server must not die with this terminal.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("failed to start the krax server")?;
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(line);
    });
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(line) if line.trim() == "ready" => Ok(()),
        Ok(_) => {
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut err);
            }
            let _ = child.wait();
            bail!("{}", err.trim());
        }
        Err(_) => {
            let _ = child.kill();
            bail!("the krax server did not start within 10s");
        }
    }
}

// ------------------------------------------------------------- one-shot API

/// One request, one reply, nothing held. Returns the raw reply object.
pub fn call(
    server: &str,
    verb: &str,
    args: Vec<Value>,
    spawn: Option<&SpawnOpts>,
) -> anyhow::Result<Value> {
    let mut s = connect(server, spawn)?;
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut req = json!({ "call": verb, "args": args });
    if let Ok(pane) = std::env::var("KRAX_PANE")
        && std::env::var("KRAX_SERVER").as_deref() == Ok(server)
    {
        req["ctx"] = json!({ "pane": pane });
    }
    proto::write_frame(&mut s, &serde_json::to_vec(&req)?)?;
    let body = proto::read_frame(&mut s, MAX_API_RESPONSE)?;
    Ok(serde_json::from_slice(&body)?)
}

/// Like [`call`] but blocks without a timeout (for `float --wait`).
pub fn call_wait(server: &str, verb: &str, args: Vec<Value>) -> anyhow::Result<Value> {
    let mut s = connect(server, None)?;
    let mut req = json!({ "call": verb, "args": args });
    if let Ok(pane) = std::env::var("KRAX_PANE") {
        req["ctx"] = json!({ "pane": pane });
    }
    proto::write_frame(&mut s, &serde_json::to_vec(&req)?)?;
    let body = proto::read_frame(&mut s, MAX_API_RESPONSE)?;
    Ok(serde_json::from_slice(&body)?)
}

/// Unwrap `{"ok":true,"result":[...]}` into the list of values.
pub fn unwrap_reply(v: Value) -> anyhow::Result<Vec<Value>> {
    if v.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(v.get("result")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    } else {
        bail!(
            "{}",
            v.get("error")
                .and_then(Value::as_str)
                .unwrap_or("request failed")
        )
    }
}

// ------------------------------------------------------------------ attach

static RESTORED: AtomicBool = AtomicBool::new(false);
static KITTY_PUSHED: AtomicBool = AtomicBool::new(false);
static MOUSE_ON: Mutex<bool> = Mutex::new(false);

fn set_mouse(out: &mut impl Write, on: bool) {
    let mut cur = MOUSE_ON.lock().unwrap_or_else(|e| e.into_inner());
    if *cur == on {
        return;
    }
    let _ = if on {
        crossterm::execute!(out, event::EnableMouseCapture)
    } else {
        crossterm::execute!(out, event::DisableMouseCapture)
    };
    *cur = on;
}

fn setup_terminal() -> io::Result<()> {
    let kitty = matches!(terminal::supports_keyboard_enhancement(), Ok(true));
    terminal::enable_raw_mode()?;
    let mut out = io::stdout();
    crossterm::execute!(
        out,
        terminal::EnterAlternateScreen,
        event::EnableBracketedPaste,
        event::EnableFocusChange,
        crossterm::cursor::Hide
    )?;
    if kitty {
        crossterm::execute!(
            out,
            event::PushKeyboardEnhancementFlags(
                event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            )
        )?;
        KITTY_PUSHED.store(true, Ordering::SeqCst);
    }
    Ok(())
}

/// Put the outer terminal back the way we found it (once).
pub fn restore_terminal() {
    if RESTORED.swap(true, Ordering::SeqCst) {
        return;
    }
    let mut out = io::stdout();
    if KITTY_PUSHED.load(Ordering::SeqCst) {
        let _ = crossterm::execute!(out, event::PopKeyboardEnhancementFlags);
    }
    set_mouse(&mut out, false);
    let _ = out.write_all(b"\x1b[0m\x1b[0 q\x1b[?2026l");
    let _ = crossterm::execute!(
        out,
        event::DisableBracketedPaste,
        event::DisableFocusChange,
        crossterm::cursor::Show,
        terminal::LeaveAlternateScreen
    );
    let _ = terminal::disable_raw_mode();
    let _ = out.flush();
}

/// Attach to (or create) a session and run until detached. Returns the exit code.
pub fn attach(server: &str, target: AttachTarget, spawn: &SpawnOpts) -> anyhow::Result<i32> {
    if !io::IsTerminal::is_terminal(&io::stdin()) || !io::IsTerminal::is_terminal(&io::stdout()) {
        bail!("krax needs a terminal to attach (stdin and stdout must be a tty)");
    }
    let mut stream = connect(server, Some(spawn))?;
    let (cols, rows) = terminal::size().unwrap_or((80, 24));
    let hello = Hello {
        version: PROTOCOL_VERSION,
        target,
        cols,
        rows,
    };
    proto::write_frame(
        &mut stream,
        &serde_json::to_vec(&json!({ "attach": hello }))?,
    )?;

    // The first reply says whether we are in.
    let first =
        proto::read_frame(&mut stream, MAX_FRAME).context("server closed the connection")?;
    let mouse = match proto::decode_msg::<ServerMsg>(&first).map_err(anyhow::Error::msg)? {
        ServerMsg::Attached { mouse, .. } => mouse,
        ServerMsg::Exit { message, code } => {
            eprintln!("{message}");
            return Ok(code);
        }
        _ => bail!("unexpected first message from server"),
    };

    setup_terminal()?;
    set_mouse(&mut io::stdout(), mouse);
    // Make sure a panic does not leave the terminal in raw mode.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));

    let mut reader = stream.try_clone()?;
    let output = std::thread::spawn(move || -> (String, i32) {
        let mut out = io::stdout();
        loop {
            let frame = match proto::read_frame(&mut reader, MAX_FRAME) {
                Ok(f) => f,
                Err(_) => return ("[lost server]".into(), 1),
            };
            match proto::decode_msg::<ServerMsg>(&frame) {
                Ok(ServerMsg::Output(bytes)) => {
                    if out.write_all(&bytes).and_then(|_| out.flush()).is_err() {
                        return ("[terminal gone]".into(), 1);
                    }
                }
                Ok(ServerMsg::Mouse(on)) => set_mouse(&mut out, on),
                Ok(ServerMsg::Exit { message, code }) => return (message, code),
                Ok(ServerMsg::Attached { .. }) => {}
                Err(_) => return ("[protocol error]".into(), 1),
            }
        }
    });

    // Input runs on its own thread so the main thread can notice when the
    // output side finishes (detach) while input is blocked in read().
    let mut writer = stream;
    std::thread::spawn(move || {
        while let Ok(ev) = event::read() {
            let Some(msg) = translate(ev) else { continue };
            let body = proto::encode_msg(&msg);
            if proto::write_frame(&mut writer, &body).is_err() {
                break;
            }
        }
    });

    let (message, code) = output.join().unwrap_or(("[client crashed]".into(), 1));
    restore_terminal();
    println!("{message}");
    Ok(code)
}

fn translate(ev: Event) -> Option<ClientMsg> {
    Some(match ev {
        Event::Key(k) => {
            let kind = match k.kind {
                KeyEventKind::Press => KeyKind::Press,
                KeyEventKind::Repeat => KeyKind::Repeat,
                KeyEventKind::Release => KeyKind::Release,
            };
            let mut mods = convert_mods(k.modifiers);
            let code = match k.code {
                event::KeyCode::Char(c) => KeyCode::Char(c),
                event::KeyCode::Enter => KeyCode::Enter,
                event::KeyCode::Tab => KeyCode::Tab,
                event::KeyCode::BackTab => {
                    mods.insert(Mods::SHIFT);
                    KeyCode::Tab
                }
                event::KeyCode::Backspace => KeyCode::Backspace,
                event::KeyCode::Esc => KeyCode::Esc,
                event::KeyCode::Left => KeyCode::Left,
                event::KeyCode::Right => KeyCode::Right,
                event::KeyCode::Up => KeyCode::Up,
                event::KeyCode::Down => KeyCode::Down,
                event::KeyCode::Home => KeyCode::Home,
                event::KeyCode::End => KeyCode::End,
                event::KeyCode::PageUp => KeyCode::PageUp,
                event::KeyCode::PageDown => KeyCode::PageDown,
                event::KeyCode::Insert => KeyCode::Insert,
                event::KeyCode::Delete => KeyCode::Delete,
                event::KeyCode::F(n) => KeyCode::F(n),
                _ => return None,
            };
            ClientMsg::Key(KeyEvent { code, mods, kind })
        }
        Event::Paste(text) => ClientMsg::Paste(text),
        Event::Resize(cols, rows) => ClientMsg::Resize { cols, rows },
        Event::FocusGained => ClientMsg::Focus(true),
        Event::FocusLost => ClientMsg::Focus(false),
        Event::Mouse(m) => {
            let button = |b: event::MouseButton| match b {
                event::MouseButton::Left => MouseButton::Left,
                event::MouseButton::Right => MouseButton::Right,
                event::MouseButton::Middle => MouseButton::Middle,
            };
            let (kind, btn) = match m.kind {
                MouseEventKind::Down(b) => (MouseKind::Down, button(b)),
                MouseEventKind::Up(b) => (MouseKind::Up, button(b)),
                MouseEventKind::Drag(b) => (MouseKind::Drag, button(b)),
                MouseEventKind::Moved => (MouseKind::Moved, MouseButton::None),
                MouseEventKind::ScrollUp => (MouseKind::ScrollUp, MouseButton::None),
                MouseEventKind::ScrollDown => (MouseKind::ScrollDown, MouseButton::None),
                MouseEventKind::ScrollLeft => (MouseKind::ScrollLeft, MouseButton::None),
                MouseEventKind::ScrollRight => (MouseKind::ScrollRight, MouseButton::None),
            };
            ClientMsg::Mouse(MouseEvent {
                kind,
                button: btn,
                col: m.column,
                row: m.row,
                mods: convert_mods(m.modifiers),
            })
        }
    })
}

fn convert_mods(m: KeyModifiers) -> Mods {
    let mut out = Mods::NONE;
    if m.contains(KeyModifiers::SHIFT) {
        out.insert(Mods::SHIFT);
    }
    if m.contains(KeyModifiers::ALT) || m.contains(KeyModifiers::META) {
        out.insert(Mods::ALT);
    }
    if m.contains(KeyModifiers::CONTROL) {
        out.insert(Mods::CTRL);
    }
    if m.contains(KeyModifiers::SUPER) {
        out.insert(Mods::SUPER);
    }
    out
}
