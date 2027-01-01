//! krax — a terminal multiplexer driven by Alt chords.

mod client;
mod config;
mod keys;
mod lua;
mod paths;
mod proto;
mod server;
mod text;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;

use anyhow::bail;
use clap::{Parser, Subcommand};
use serde_json::{Value, json};

use client::SpawnOpts;
use proto::AttachTarget;

#[derive(Parser)]
#[command(
    name = "krax",
    version,
    about = "A terminal multiplexer driven by Alt chords"
)]
struct Cli {
    /// Server name: each name is a separate server with its own sessions
    /// (defaults to `$KRAX_SERVER`, or `"default"` when unset).
    #[arg(short = 'L', long = "server", global = true)]
    server: Option<String>,
    /// Config file to load when this command starts the server.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Do not load runtimepath plugins (when this command starts the server).
    #[arg(long, global = true)]
    no_plugins: bool,
    /// Attach even from inside a krax pane.
    #[arg(short = 'f', long, global = true)]
    force: bool,
    /// Open this folder: attach to its session, or start one there
    /// (default: the current folder).
    path: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a session (and attach to it unless -d).
    New {
        /// Session name (default: picked from the directory).
        #[arg(short = 's', long)]
        name: Option<String>,
        /// Start directory.
        #[arg(short = 'c', long)]
        cwd: Option<PathBuf>,
        /// Create it without attaching.
        #[arg(short = 'd', long)]
        detached: bool,
        /// Attach instead if a session with this name exists.
        #[arg(short = 'A', long)]
        attach_existing: bool,
        /// The command to run in the first pane (default: your shell).
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Attach to a session (the most recent one by default).
    #[command(visible_alias = "a")]
    Attach {
        #[arg(short = 't', long)]
        target: Option<String>,
    },
    /// List sessions.
    #[command(visible_alias = "list")]
    Ls,
    /// Kill a session.
    Kill {
        #[arg(short = 't', long)]
        target: String,
    },
    /// Stop the server and everything running in it.
    KillServer,
    /// Rename a session.
    Rename { old: String, new: String },
    /// Change a session's folder: new tabs, panes and floats start there.
    ///
    /// Your shell goes along if its startup file has the `shell-init` line.
    Cd {
        /// The new folder (default: the current one).
        dir: Option<PathBuf>,
        /// Session to change (default: the one this pane belongs to).
        #[arg(short = 't', long)]
        target: Option<String>,
    },
    /// Open an ad-hoc float in the current session running a command.
    Float {
        /// Width in percent of the session area.
        #[arg(short = 'w', long)]
        width: Option<u16>,
        /// Height in percent of the session area.
        #[arg(short = 'H', long = "height")]
        height: Option<u16>,
        #[arg(long)]
        title: Option<String>,
        /// Session to open it in (default: the one this pane belongs to).
        #[arg(short = 't', long)]
        target: Option<String>,
        /// Start directory (default: the focused pane's).
        #[arg(short = 'c', long)]
        cwd: Option<PathBuf>,
        /// Block until the command exits and pass its exit code through.
        #[arg(long)]
        wait: bool,
        /// Keep the float open after the command exits.
        #[arg(long)]
        keep: bool,
        /// Appear and go at once instead of dissolving in and out.
        #[arg(long)]
        no_animate: bool,
        /// Set a variable for the command (repeatable).
        #[arg(short = 'e', long = "env", value_name = "NAME=VALUE", value_parser = parse_var)]
        env: Vec<(String, String)>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Send text to a pane (escapes like \r are not interpreted; use $'..').
    Send {
        /// Pane id (default: the focused pane).
        #[arg(short = 'p', long)]
        pane: Option<String>,
        text: String,
    },
    /// One API call; prints the reply exactly as the wire carries it.
    Api {
        verb: String,
        /// Arguments as JSON values (a bare word is taken as a string).
        args: Vec<String>,
    },
    /// Print the plain-Lua client library other programs use to talk to krax.
    LuaApi,
    /// Print the zsh/bash hook that lets the shell follow `krax cd`.
    ///
    /// Add to ~/.zshrc or ~/.bashrc: eval "$(krax shell-init)"
    ShellInit,
    /// Check a config file without starting anything.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Run the server in the foreground (normally started for you).
    Server {
        /// Print `ready` once listening, then detach stdio.
        #[arg(long, hide = true)]
        daemon: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Load the config (default ~/.config/krax/init.lua) and report problems.
    Check { path: Option<PathBuf> },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("krax: {}", text::printable(&format!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}

fn parse_var(s: &str) -> Result<(String, String), String> {
    let (k, v) = s.split_once('=').ok_or("expected NAME=VALUE")?;
    config::check_env_name(k)?;
    Ok((k.to_string(), v.to_string()))
}

fn nesting_guard(force: bool) -> anyhow::Result<()> {
    if !force && std::env::var_os("KRAX").is_some_and(|v| !v.is_empty()) {
        bail!("refusing to attach from inside a krax pane (unset $KRAX or pass -f)");
    }
    Ok(())
}

/// The folder in `krax <folder>`. A mistyped command ends up here too.
fn folder(p: &std::path::Path) -> anyhow::Result<PathBuf> {
    match p.canonicalize() {
        Ok(dir) if dir.is_dir() => Ok(dir),
        Ok(_) => bail!("{} is not a folder", p.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!(
                "no folder or command named '{}' (see krax --help)",
                p.display()
            )
        }
        Err(e) => bail!("cannot open {}: {e}", p.display()),
    }
}

fn cwd_string(p: Option<PathBuf>) -> Option<String> {
    let p = p.or_else(|| std::env::current_dir().ok())?;
    let p = if p.is_relative() {
        std::env::current_dir().ok()?.join(p)
    } else {
        p
    };
    Some(p.to_string_lossy().into_owned())
}

fn run(cli: Cli) -> anyhow::Result<i32> {
    let spawn = SpawnOpts {
        config: cli.config.clone(),
        no_plugins: cli.no_plugins,
    };
    let server = cli
        .server
        .or_else(|| std::env::var("KRAX_SERVER").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "default".to_string());
    let Some(cmd) = cli.cmd else {
        let dir = cli.path.as_deref().map(folder).transpose()?;
        nesting_guard(cli.force)?;
        let cwd = cwd_string(dir);
        return client::attach(
            &server,
            AttachTarget::New {
                name: cwd
                    .as_deref()
                    .map(|c| paths::session_name_for_dir(std::path::Path::new(c))),
                cwd,
                command: None,
                attach_existing: true,
                by_dir: true,
            },
            &spawn,
        );
    };
    if let Some(p) = cli.path {
        bail!(
            "give either a folder ({}) or a command, not both",
            p.display()
        );
    }
    match cmd {
        Cmd::New {
            name,
            cwd,
            detached,
            attach_existing,
            command,
        } => {
            let cwd = cwd_string(cwd);
            let name = name.or_else(|| {
                // `krax new -A`: the session named after the directory.
                attach_existing
                    .then(|| {
                        cwd.as_deref()
                            .map(|c| paths::session_name_for_dir(std::path::Path::new(c)))
                    })
                    .flatten()
            });
            let command = (!command.is_empty()).then_some(command);
            if detached {
                let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
                let reply = client::call(
                    &server,
                    "new_session",
                    vec![json!({
                        "name": name, "cwd": cwd, "command": command,
                        "cols": cols, "rows": rows, "attach_existing": attach_existing,
                        "env": client::environment(),
                    })],
                    Some(&spawn),
                )?;
                let result = client::unwrap_reply(reply)?;
                if let Some(n) = result.first().and_then(Value::as_str) {
                    println!("{n}");
                }
                return Ok(0);
            }
            nesting_guard(cli.force)?;
            client::attach(
                &server,
                AttachTarget::New {
                    name,
                    cwd,
                    command,
                    attach_existing,
                    by_dir: false,
                },
                &spawn,
            )
        }
        Cmd::Attach { target } => {
            nesting_guard(cli.force)?;
            // Attaching never starts a server: there would be nothing to attach to.
            if client::connect(&server, None).is_err() {
                bail!("no krax server running (start one with `krax` or `krax new`)");
            }
            let t = match target {
                Some(t) => AttachTarget::Existing(t),
                None => AttachTarget::Recent,
            };
            client::attach(&server, t, &spawn)
        }
        Cmd::Ls => {
            let reply = match client::call(&server, "sessions", vec![], None) {
                Ok(r) => r,
                Err(_) => {
                    eprintln!("no krax server running");
                    return Ok(1);
                }
            };
            let result = client::unwrap_reply(reply)?;
            let list = result
                .first()
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if list.is_empty() {
                println!("no sessions");
            }
            for s in list {
                let attached = s["attached"].as_u64().unwrap_or(0);
                println!(
                    "{}: {} tab{}{}{}  {}",
                    text::printable(s["name"].as_str().unwrap_or("?")),
                    s["tabs"],
                    if s["tabs"].as_u64() == Some(1) {
                        ""
                    } else {
                        "s"
                    },
                    match s["floats"].as_u64() {
                        Some(0) | None => String::new(),
                        Some(n) => format!(", {n} float{}", if n == 1 { "" } else { "s" }),
                    },
                    if attached > 0 {
                        format!(" (attached: {attached})")
                    } else {
                        String::new()
                    },
                    text::printable(s["cwd"].as_str().unwrap_or("")),
                );
            }
            Ok(0)
        }
        Cmd::Kill { target } => {
            client::unwrap_reply(client::call(
                &server,
                "kill_session",
                vec![json!(target)],
                None,
            )?)?;
            Ok(0)
        }
        Cmd::KillServer => {
            match client::call(&server, "kill_server", vec![], None) {
                Ok(r) => {
                    client::unwrap_reply(r)?;
                }
                Err(_) => eprintln!("no krax server running"),
            }
            Ok(0)
        }
        Cmd::Rename { old, new } => {
            let r = client::call(&server, "rename", vec![json!(new), json!(old)], None)?;
            let result = client::unwrap_reply(r)?;
            if let Some(n) = result.first().and_then(Value::as_str) {
                println!("{n}");
            }
            Ok(0)
        }
        Cmd::Cd { dir, target } => {
            let dir = cwd_string(dir);
            let r = client::call(&server, "chdir", vec![json!(dir), json!(target)], None)?;
            let result = client::unwrap_reply(r)?;
            if let Some(d) = result.first().and_then(Value::as_str) {
                println!("{}", text::printable(d));
            }
            Ok(0)
        }
        Cmd::Float {
            width,
            height,
            title,
            target,
            cwd,
            wait,
            keep,
            no_animate,
            env,
            command,
        } => {
            let req = json!({
                "command": command,
                "width": width,
                "height": height,
                "title": title,
                "session": target,
                "cwd": cwd.map(|c| c.to_string_lossy().into_owned()),
                "wait": wait,
                "close_on_exit": !keep,
                "animate": !no_animate,
                "env": env.into_iter().collect::<BTreeMap<_, _>>(),
            });
            if wait {
                let reply = client::call_wait(&server, "float_open", vec![req])?;
                let result = client::unwrap_reply(reply)?;
                Ok(result.first().and_then(Value::as_i64).unwrap_or(0) as i32)
            } else {
                let r = client::call(&server, "float_open", vec![req], None)?;
                client::unwrap_reply(r)?;
                Ok(0)
            }
        }
        Cmd::Send { pane, text } => {
            let r = client::call(&server, "send", vec![json!(pane), json!(text)], None)?;
            client::unwrap_reply(r)?;
            Ok(0)
        }
        Cmd::Api { verb, args } => {
            let args: Vec<Value> = args
                .iter()
                .map(|a| serde_json::from_str(a).unwrap_or_else(|_| json!(a)))
                .collect();
            let reply = match client::call(&server, &verb, args, None) {
                Ok(r) => r,
                // The one-shot prints the wire shape, even for "nobody home".
                Err(e) => proto::api_err(e.to_string()),
            };
            println!("{}", serde_json::to_string(&reply)?);
            Ok(0)
        }
        Cmd::ShellInit => {
            print!("{}", include_str!("shell-init.sh"));
            Ok(0)
        }
        Cmd::LuaApi => {
            print!("{}", server::api::CLIENT_LUA_SRC);
            Ok(0)
        }
        Cmd::Config {
            cmd: ConfigCmd::Check { path },
        } => {
            let path = path.or(cli.config);
            let state = Rc::new(RefCell::new(server::state::State::new(
                config::Config::default(),
                server.clone(),
                paths::socket_path(&server),
            )));
            match lua::LuaHost::load(state, path.as_deref(), cli.no_plugins, None) {
                Ok((host, cfg)) => {
                    let src = host
                        .config_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "built-in defaults (no init.lua found)".into());
                    println!("ok: {src}");
                    println!(
                        "  {} key bindings, {} floats, status {}",
                        cfg.keys.len(),
                        cfg.floats.len(),
                        if cfg.status.enabled { "on" } else { "off" }
                    );
                    if host.warnings.is_empty() {
                        Ok(0)
                    } else {
                        Ok(2)
                    }
                }
                Err(e) => {
                    eprintln!("{}", text::printable(&e));
                    Ok(1)
                }
            }
        }
        Cmd::Server { daemon } => {
            server::run(server::ServerOptions {
                name: server,
                config: cli.config,
                no_plugins: cli.no_plugins,
                daemon,
            })?;
            Ok(0)
        }
    }
}
