//! End-to-end tests against the real binary: each test runs its own server
//! (`-L <name>`) under a private runtime, state and config directory.

use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_krax");

struct Krax {
    root: PathBuf,
}

impl Krax {
    fn new(test: &str) -> Krax {
        let root = std::env::temp_dir().join(format!("krax-it-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["rt", "state", "config"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        Krax { root }
    }

    fn cmd(&self, server: &str) -> Command {
        let mut c = Command::new(BIN);
        c.env("XDG_RUNTIME_DIR", self.root.join("rt"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("SHELL", "/bin/sh")
            .env("PS1", "$ ")
            .env("ENV", "/dev/null")
            .env_remove("KRAX")
            .env_remove("KRAX_PANE")
            .env_remove("KRAX_SERVER")
            .arg("-L")
            .arg(server)
            .current_dir(&self.root);
        c
    }

    fn run(&self, server: &str, args: &[&str]) -> Output {
        self.cmd(server).args(args).output().expect("run krax")
    }

    fn api(&self, server: &str, verb: &str, args: &[Value]) -> Value {
        let mut c = self.cmd(server);
        c.arg("api").arg(verb);
        for a in args {
            c.arg(a.to_string());
        }
        let out = c.output().expect("run krax api");
        assert!(out.status.success(), "api exits 0 even on refusal");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "api {verb}: bad json ({e}): {}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    }

    fn result(&self, server: &str, verb: &str, args: &[Value]) -> Value {
        let r = self.api(server, verb, args);
        assert_eq!(r["ok"], json!(true), "{verb} failed: {r}");
        r["result"][0].clone()
    }

    fn screen(&self, server: &str) -> String {
        self.result(server, "screen_text", &[])
            .as_str()
            .unwrap_or("")
            .to_string()
    }

    /// A session "work" on server `inner`, attached from a pane of server
    /// `outer`: what is sent to `outer` is typed at the client, and
    /// `outer`'s screen is what the client shows.
    fn attached(test: &str, init: &str) -> Krax {
        let k = Krax::new(test);
        let dir = k.root.join("config").join("krax");
        std::fs::create_dir_all(&dir).unwrap();
        let init = format!("local krax = require('krax')\n{init}");
        std::fs::write(dir.join("init.lua"), init).unwrap();
        let new = ["new", "-d", "-s", "work", "--", "/bin/sh"];
        assert!(k.run("inner", &new).status.success());
        // The outer server only stands in for a terminal: no config.
        std::fs::write(dir.join("init.lua"), "").unwrap();
        let attach = format!(
            "XDG_RUNTIME_DIR={} exec {BIN} -f -L inner attach -t work",
            k.root.join("rt").display()
        );
        let host = ["new", "-d", "-s", "host", "--", "/bin/sh", "-c", &attach];
        assert!(k.run("outer", &host).status.success());
        k.wait_for("client attached", || {
            k.result("inner", "sessions", &[])[0]["attached"] == json!(1)
        });
        k.wait_for("the client's screen", || k.screen("outer").contains("work"));
        k
    }

    /// Type at the attached client (raw terminal input).
    fn client_types(&self, bytes: &str) {
        assert!(self.run("outer", &["send", bytes]).status.success());
    }

    /// Type into the inner session's focused pane.
    fn pane_types(&self, text: &str) {
        assert!(self.run("inner", &["send", text]).status.success());
    }

    /// Poll until `f` holds (servers and shells start asynchronously).
    fn wait_for(&self, what: &str, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if f() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for {what}");
    }
}

impl Drop for Krax {
    fn drop(&mut self) {
        for server in ["main", "outer", "inner"] {
            let _ = self.run(server, &["kill-server"]);
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_detached_session_runs_commands_and_reports_its_screen() {
    let k = Krax::new("send");
    let out = k.run("main", &["new", "-d", "-s", "work", "--", "/bin/sh"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "work");

    // The reply shape is the family's: a list of return values plus a count.
    let r = k.api("main", "sessions", &[]);
    assert_eq!(r["ok"], json!(true));
    assert_eq!(r["n"], json!(1));
    assert_eq!(r["result"][0][0]["name"], json!("work"));

    assert!(
        k.run("main", &["send", "echo krax-$((6*7))\r"])
            .status
            .success()
    );
    k.wait_for("echo output", || k.screen("main").contains("krax-42"));

    let panes = k.result("main", "panes", &[]);
    assert_eq!(panes.as_array().unwrap().len(), 1);
    assert_eq!(panes[0]["focused"], json!(true));

    let vt = k.result("main", "screen_text", &[json!({ "format": "vt" })]);
    assert!(vt.as_str().unwrap().contains("krax-42"));

    // A refusal is an answer, not a failure.
    let r = k.api("main", "no_such_verb", &[]);
    assert_eq!(r["ok"], json!(false));
    assert!(r["error"].as_str().unwrap().contains("no such call"));
}

#[test]
fn hidden_floats_keep_running_and_wait_passes_the_exit_code() {
    let k = Krax::new("floats");
    assert!(
        k.run("main", &["new", "-d", "-s", "work", "--", "/bin/sh"])
            .status
            .success()
    );

    let out = k.run(
        "main",
        &[
            "float", "-t", "work", "--title", "bg", "--", "sh", "-c", "sleep 30",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let floats = k.result("main", "floats", &[]);
    let name = floats[0]["name"].as_str().unwrap().to_string();
    assert_eq!(floats[0]["visible"], json!(true));

    assert_eq!(k.result("main", "float_hide", &[json!(name)]), json!(false));
    let floats = k.result("main", "floats", &[]);
    assert_eq!(floats[0]["visible"], json!(false));
    let pane = k.result("main", "pane", &[floats[0]["pane"].clone()]);
    assert_eq!(
        pane["exited"],
        Value::Null,
        "a hidden float's program keeps running"
    );

    assert_eq!(k.result("main", "float_show", &[json!(name)]), json!(true));

    let out = k.run(
        "main",
        &["float", "-t", "work", "--wait", "--", "sh", "-c", "exit 7"],
    );
    assert_eq!(out.status.code(), Some(7));
}

#[test]
fn sessions_are_listed_renamed_and_killed() {
    let k = Krax::new("sessions");
    assert!(
        k.run("main", &["new", "-d", "-s", "one", "--", "/bin/sh"])
            .status
            .success()
    );
    assert!(
        k.run("main", &["new", "-d", "-s", "two", "--", "/bin/sh"])
            .status
            .success()
    );
    let dup = k.run("main", &["new", "-d", "-s", "one", "--", "/bin/sh"]);
    assert!(!dup.status.success(), "duplicate names are refused");
    assert!(
        k.run("main", &["new", "-d", "-A", "-s", "one"])
            .status
            .success(),
        "-A reuses"
    );

    assert!(k.run("main", &["rename", "two", "deux"]).status.success());
    let ls = String::from_utf8_lossy(&k.run("main", &["ls"]).stdout).to_string();
    assert!(ls.contains("one:") && ls.contains("deux:"), "{ls}");

    assert!(k.run("main", &["kill", "-t", "deux"]).status.success());
    let ls = String::from_utf8_lossy(&k.run("main", &["ls"]).stdout).to_string();
    assert!(!ls.contains("deux"), "{ls}");

    // The server goes away with its last session.
    assert!(k.run("main", &["kill", "-t", "one"]).status.success());
    k.wait_for("server exit", || {
        k.api("main", "sessions", &[])["ok"] == json!(false)
    });
}

/// Typing `exit` in a session's last shell ends the session and the client
/// leaves krax with it; it is not handed some other session that happens to
/// be running. That other session keeps running, unattached.
#[test]
fn exiting_the_last_shell_leaves_krax_instead_of_switching() {
    let k = Krax::new("exit");
    for s in ["other", "work"] {
        assert!(
            k.run("inner", &["new", "-d", "-s", s, "--", "/bin/sh"])
                .status
                .success()
        );
    }
    let rt = k.root.join("rt");
    // No `exec`: the outer shell outlives the client, so its last words and
    // the marker after it stay on the outer screen.
    let attach = format!(
        "XDG_RUNTIME_DIR={} {BIN} -f -L inner attach -t work; echo client-left; sleep 30",
        rt.display()
    );
    assert!(
        k.run(
            "outer",
            &["new", "-d", "-s", "host", "--", "/bin/sh", "-c", &attach],
        )
        .status
        .success()
    );
    k.wait_for("status bar", || {
        k.screen("outer").lines().any(|l| l.starts_with(" work "))
    });

    assert!(k.run("outer", &["send", "exit\r"]).status.success());
    k.wait_for("client left", || {
        let s = k.screen("outer");
        s.contains("[exited from session work]") && s.contains("client-left")
    });
    let sessions = k.result("inner", "sessions", &[]);
    let sessions = sessions.as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["name"], json!("other"));
    assert_eq!(sessions[0]["attached"], json!(0));
}

/// Killing your own session from the picker is the exception: you were
/// choosing a session, so you stay in krax, on another one, still picking.
#[test]
fn killing_your_own_session_in_the_picker_keeps_you_picking() {
    let k = Krax::new("pickkill");
    for s in ["other", "work"] {
        assert!(
            k.run("inner", &["new", "-d", "-s", s, "--", "/bin/sh"])
                .status
                .success()
        );
    }
    let rt = k.root.join("rt");
    let attach = format!(
        "XDG_RUNTIME_DIR={} exec {BIN} -f -L inner attach -t work",
        rt.display()
    );
    assert!(
        k.run(
            "outer",
            &["new", "-d", "-s", "host", "--", "/bin/sh", "-c", &attach],
        )
        .status
        .success()
    );
    k.wait_for("status bar", || {
        k.screen("outer").lines().any(|l| l.starts_with(" work "))
    });

    // alt+w opens the picker on the current session; x asks, y kills it.
    // Each key waits for the screen it is meant for.
    assert!(!k.screen("outer").contains("other"));
    assert!(k.run("outer", &["send", "\x1bw"]).status.success());
    k.wait_for("picker", || k.screen("outer").contains("other"));
    assert!(k.run("outer", &["send", "x"]).status.success());
    k.wait_for("kill question", || {
        k.screen("outer").contains("kill session 'work'?")
    });
    assert!(k.run("outer", &["send", "y"]).status.success());

    k.wait_for("moved to other", || {
        let s = k.result("inner", "sessions", &[]);
        let s = s.as_array().unwrap();
        s.len() == 1 && s[0]["name"] == json!("other") && s[0]["attached"] == json!(1)
    });
    assert!(!k.screen("outer").contains("[exited from session"));
}

/// Run a real attached client inside a pane of a second krax server: the
/// outer pane's screen is exactly what the client drew, so this checks the
/// client, the attach protocol, the compositor and the diff renderer.
#[test]
fn an_attached_client_renders_splits_and_detaches() {
    let k = Krax::new("attach");
    assert!(
        k.run("inner", &["new", "-d", "-s", "work", "--", "/bin/sh"])
            .status
            .success()
    );
    let rt = k.root.join("rt");
    let attach = format!(
        "XDG_RUNTIME_DIR={} exec {BIN} -f -L inner attach -t work",
        rt.display()
    );
    let out = k.run(
        "outer",
        &["new", "-d", "-s", "host", "--", "/bin/sh", "-c", &attach],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The status bar names the session.
    k.wait_for("status bar", || {
        k.screen("outer").lines().any(|l| l.starts_with(" work "))
    });
    assert_eq!(k.result("inner", "sessions", &[])[0]["attached"], json!(1));

    // Typing goes to the focused pane.
    assert!(
        k.run("outer", &["send", "echo through-the-client\r"])
            .status
            .success()
    );
    k.wait_for("echo via client", || {
        k.screen("outer")
            .lines()
            .filter(|l| l.contains("through-the-client"))
            .count()
            >= 2
    });

    // alt+v splits right: two panes side by side with a separator.
    assert!(k.run("outer", &["send", "\x1bv"]).status.success());
    k.wait_for("split", || {
        k.result("inner", "panes", &[]).as_array().unwrap().len() == 2
    });
    k.wait_for("separator", || k.screen("outer").contains('│'));

    // alt+f shows the scratch float with a border; alt+f again hides it.
    assert!(k.run("outer", &["send", "\x1bf"]).status.success());
    k.wait_for("float border", || k.screen("outer").contains("╭─ scratch"));
    assert!(k.run("outer", &["send", "\x1bf"]).status.success());
    k.wait_for("float hidden", || !k.screen("outer").contains("╭─ scratch"));

    // alt+d detaches; the session keeps running.
    assert!(k.run("outer", &["send", "\x1bd"]).status.success());
    k.wait_for("detach", || {
        k.result("inner", "sessions", &[])[0]["attached"] == json!(0)
    });
    assert_eq!(k.result("inner", "panes", &[]).as_array().unwrap().len(), 3);
}

#[test]
fn config_check_reports_problems_with_file_and_line() {
    let k = Krax::new("config");
    let good = k.root.join("good.lua");
    std::fs::write(
        &good,
        "local krax = require('krax')\nkrax.keys['alt+y'] = krax.action.float.toggle('yazi')\n\
         krax.floats.yazi = { command = 'yazi', per_cwd = true }\n",
    )
    .unwrap();
    let out = k.run("main", &["config", "check", good.to_str().unwrap()]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let bad = k.root.join("bad.lua");
    std::fs::write(
        &bad,
        "local krax = require('krax')\n\nkrax.on.nope(function() end)\n",
    )
    .unwrap();
    let out = k.run("main", &["config", "check", bad.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("bad.lua:3") && err.contains("unknown event"),
        "{err}"
    );

    // A failing config stops the server from starting, with the reason.
    let out = k.run("main", &["--config", bad.to_str().unwrap(), "new", "-d"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("bad.lua:3"));
}

#[test]
fn the_client_stub_is_plain_lua_and_matches_the_verbs() {
    let k = Krax::new("stub");
    let out = k.run("main", &["lua-api"]);
    let src = String::from_utf8_lossy(&out.stdout);
    assert!(src.contains("KRAX_SOCKET"));
    assert!(
        k.run("main", &["new", "-d", "-s", "work", "--", "/bin/sh"])
            .status
            .success()
    );
    let verbs = k.result("main", "verbs", &[]);
    for v in verbs.as_array().unwrap() {
        assert!(
            src.contains(&format!("\"{}\"", v.as_str().unwrap())),
            "stub lacks {v}"
        );
    }
}

/// The bytes a kitty-graphics program writes: a fex/ratatui-image style
/// virtual placement drawn with placeholder cells (image 77, 4x2 cells), then
/// a `kitten icat` style direct placement at the cursor (image 88, 3x2).
fn kitty_images_demo() -> String {
    let px = "/wAA/wAA/wAA/wAA"; // 2x2 red RGB, base64
    let ph = '\u{10EEEE}';
    let (d0, d1) = ('\u{305}', '\u{30D}');
    let mut s = String::new();
    s += &format!("\x1b_Ga=T,U=1,f=24,s=2,v=2,i=77,c=4,r=2,q=2;{px}\x1b\\");
    s += &format!("\x1b[38;5;77m{ph}{d0}{d0}{ph}{ph}{ph}\x1b[0m\r\n");
    s += &format!("\x1b[38;5;77m{ph}{d1}{d0}{ph}{ph}{ph}\x1b[0m\r\n");
    s += &format!("\x1b_Ga=T,f=24,s=2,v=2,i=88,c=3,r=2,q=2;{px}\x1b\\\r\n\r\n");
    s
}

fn drawn(k: &Krax, server: &str) -> Vec<(i64, i64, i64)> {
    let r = k.result(server, "images", &[]);
    let mut v: Vec<(i64, i64, i64)> = r["drawn"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (
                d["row"].as_i64().unwrap(),
                d["col"].as_i64().unwrap(),
                d["cols"].as_i64().unwrap(),
            )
        })
        .collect();
    v.sort();
    v
}

/// Images a program shows in a pane reach the client's terminal (here a
/// second krax, whose libghostty draws them exactly like forn would), clip
/// under floats and come back when the float hides.
#[test]
fn kitty_images_reach_the_outer_terminal_and_hide_under_floats() {
    let k = Krax::new("images");
    std::fs::write(k.root.join("img.bin"), kitty_images_demo()).unwrap();
    assert!(
        k.run("inner", &["new", "-d", "-s", "work", "--", "/bin/sh"])
            .status
            .success()
    );
    let attach = format!(
        "XDG_RUNTIME_DIR={} exec {BIN} -f -L inner attach -t work",
        k.root.join("rt").display()
    );
    assert!(
        k.run(
            "outer",
            &["new", "-d", "-s", "host", "--", "/bin/sh", "-c", &attach]
        )
        .status
        .success()
    );
    k.wait_for("client attached", || {
        k.result("inner", "sessions", &[])[0]["attached"] == json!(1)
    });

    assert!(
        k.run("inner", &["send", "clear; cat img.bin\r"])
            .status
            .success()
    );
    // Rows 0-1: the placeholder image (4 wide); rows 2-3: the direct one (3 wide).
    let expected = vec![(0, 0, 4), (1, 0, 4), (2, 0, 3), (3, 0, 3)];
    k.wait_for("images drawn by the outer terminal", || {
        drawn(&k, "outer") == expected
    });

    // The pane itself keeps the program's own ids; the outer one gets krax's.
    let inner = k.result("inner", "images", &[]);
    let ids: Vec<i64> = inner["placements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["image"].as_i64().unwrap())
        .collect();
    assert!(ids.contains(&77) && ids.contains(&88), "{inner}");

    let out = k.run(
        "inner",
        &[
            "float", "-t", "work", "-w", "100", "-H", "100", "--title", "cover", "--", "sh", "-c",
            "sleep 30",
        ],
    );
    assert!(out.status.success());
    k.wait_for("images hidden under the float", || {
        drawn(&k, "outer").is_empty()
    });

    let floats = k.result("inner", "floats", &[]);
    let name = floats[0]["name"].as_str().unwrap().to_string();
    assert_eq!(
        k.result("inner", "float_hide", &[json!(name)]),
        json!(false)
    );
    k.wait_for("images back", || drawn(&k, "outer") == expected);
}

/// Whether `screen` shows a float coming or going (the rain's and the
/// dissolve's glyphs; nothing else on these screens draws katakana).
fn shows_pieces(screen: &str) -> bool {
    screen
        .chars()
        .any(|c| ('\u{ff71}'..='\u{ff9d}').contains(&c) || "▓▒░".contains(c))
}

/// Watch `server`'s screen for `ms` and report whether pieces ever showed.
fn saw_pieces(k: &Krax, server: &str, ms: u64) -> bool {
    let until = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < until {
        if shows_pieces(&k.screen(server)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Floats rain in when shown, are wiped away when hidden and when their
/// program exits — while the API reports the new state at once.
#[test]
fn floats_rain_in_and_out() {
    let k = Krax::new("dissolve");
    let dir = k.root.join("config").join("krax");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("init.lua"),
        r#"local krax = require("krax")
krax.animations = { show = 1500, hide = 1500 }
krax.floats.slow = { command = "echo MARKER-IN-FLOAT; sleep 60", title = "slowfloat", width = 60, height = 60 }
krax.floats.quick = { command = "echo QUICK-FLOAT; sleep 2", title = "quickfloat", width = 60, height = 60 }
"#,
    )
    .unwrap();
    assert!(
        k.run("inner", &["new", "-d", "-s", "work", "--", "/bin/sh"])
            .status
            .success()
    );
    let attach = format!(
        "XDG_RUNTIME_DIR={} exec {BIN} -f -L inner attach -t work",
        k.root.join("rt").display()
    );
    assert!(
        k.run(
            "outer",
            &["new", "-d", "-s", "host", "--", "/bin/sh", "-c", &attach]
        )
        .status
        .success()
    );
    k.wait_for("client attached", || {
        k.result("inner", "sessions", &[])[0]["attached"] == json!(1)
    });
    k.wait_for("status bar", || {
        k.screen("outer").lines().any(|l| l.starts_with(" work "))
    });
    let visible = |name: &str| {
        k.result("inner", "floats", &[])
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == json!(name) && f["visible"] == json!(true))
    };

    // Opening: shown at once as far as the API goes, falling into place on
    // screen, then whole.
    assert_eq!(
        k.result("inner", "float_show", &[json!("slow"), json!("work")]),
        json!(true)
    );
    assert!(visible("slow"));
    assert!(saw_pieces(&k, "outer", 1200), "pieces while opening");
    k.wait_for("the whole float", || {
        let s = k.screen("outer");
        s.contains("╭─ slowfloat") && s.contains("MARKER-IN-FLOAT") && !shows_pieces(&s)
    });

    // Hiding: hidden at once, breaking apart on screen, then gone.
    assert_eq!(
        k.result("inner", "float_hide", &[json!("slow"), json!("work")]),
        json!(false)
    );
    assert!(!visible("slow"));
    assert!(saw_pieces(&k, "outer", 1200), "pieces while hiding");
    k.wait_for("float gone", || {
        let s = k.screen("outer");
        !s.contains("slowfloat") && !s.contains("MARKER-IN-FLOAT") && !shows_pieces(&s)
    });

    // Closing: the program exits, the float is gone from the API, and what
    // it last showed still breaks apart on screen.
    k.result("inner", "float_show", &[json!("quick"), json!("work")]);
    k.wait_for("quick float whole", || {
        let s = k.screen("outer");
        s.contains("╭─ quickfloat") && !shows_pieces(&s)
    });
    k.wait_for("quick float closed", || {
        k.result("inner", "floats", &[])
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["name"] != json!("quick"))
    });
    assert!(saw_pieces(&k, "outer", 1200), "pieces after closing");
    k.wait_for("closed float gone", || {
        let s = k.screen("outer");
        !s.contains("QUICK-FLOAT") && !shows_pieces(&s)
    });
}

/// Going from one float to another hides the one that was up; an ad-hoc
/// float (a picker a program opens) still goes on top of it.
#[test]
fn switching_floats_hides_the_one_that_was_up() {
    let k = Krax::new("switch");
    let dir = k.root.join("config").join("krax");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("init.lua"),
        r#"local krax = require("krax")
krax.floats.one = { command = "sleep 60" }
krax.floats.two = { command = "sleep 60" }
"#,
    )
    .unwrap();
    assert!(
        k.run("main", &["new", "-d", "-s", "work", "--", "/bin/sh"])
            .status
            .success()
    );
    let shown = || -> Vec<String> {
        k.result("main", "floats", &[])
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["visible"] == json!(true))
            .map(|f| f["name"].as_str().unwrap().to_string())
            .collect()
    };
    let toggle = |name: &str| k.result("main", "float_toggle", &[json!(name), json!("work")]);

    assert_eq!(toggle("one"), json!(true));
    assert_eq!(shown(), ["one"]);
    // A float that does not exist yet: spawned, and the other one goes.
    assert_eq!(toggle("two"), json!(true));
    assert_eq!(shown(), ["two"]);
    // One that already runs: shown again, and the other one goes.
    assert_eq!(toggle("one"), json!(true));
    assert_eq!(shown(), ["one"]);
    // Toggling the one that is up hides it, leaving none.
    assert_eq!(toggle("one"), json!(false));
    assert!(shown().is_empty());

    // An ad-hoc float opens on top without hiding anything.
    toggle("two");
    let out = k.run("main", &["float", "-t", "work", "--", "sleep", "60"]);
    assert!(out.status.success());
    let mut now = shown();
    now.sort();
    assert_eq!(now.len(), 2, "{now:?}");
    assert!(now.contains(&"two".to_string()));
}

/// Dragging over text in a pane selects it, copies it on release and a
/// middle click pastes it; a double click takes a word — like forn.
#[test]
fn dragging_selects_and_copies_text_like_forn() {
    let k = Krax::new("select");
    assert!(
        k.run("inner", &["new", "-d", "-s", "work", "--", "/bin/sh"])
            .status
            .success()
    );
    let attach = format!(
        "XDG_RUNTIME_DIR={} exec {BIN} -f -L inner attach -t work",
        k.root.join("rt").display()
    );
    assert!(
        k.run(
            "outer",
            &["new", "-d", "-s", "host", "--", "/bin/sh", "-c", &attach]
        )
        .status
        .success()
    );
    k.wait_for("client attached", || {
        k.result("inner", "sessions", &[])[0]["attached"] == json!(1)
    });
    assert!(
        k.run("inner", &["send", "echo pick these words\r"])
            .status
            .success()
    );
    // Where the output line is on the client's screen (1-based, as SGR
    // mouse reports count).
    let mut at = None;
    k.wait_for("the text to select", || {
        at = k.screen("outer").lines().enumerate().find_map(|(r, l)| {
            (l.trim_end() == "pick these words").then_some((1u16, r as u16 + 1))
        });
        at.is_some()
    });
    let (x, y) = at.unwrap();
    let mouse = |bytes: String| assert!(k.run("outer", &["send", &bytes]).status.success());
    let prompt_shows = |text: &str| {
        k.screen("inner")
            .lines()
            .any(|l| l.trim_end() == format!("$ {text}"))
    };

    // Press on the first letter, drag to the last, let go.
    let end = x + 15;
    mouse(format!(
        "\x1b[<0;{x};{y}M\x1b[<32;{};{y}M\x1b[<32;{end};{y}M\x1b[<0;{end};{y}m",
        x + 5
    ));
    k.wait_for("copied", || k.screen("outer").contains("copied"));
    // A middle click types what was copied.
    mouse(format!("\x1b[<1;{x};{y}M\x1b[<1;{x};{y}m"));
    k.wait_for("the paste", || prompt_shows("pick these words"));

    // A double click on "these" takes just that word.
    assert!(k.run("inner", &["send", "\x15"]).status.success());
    std::thread::sleep(Duration::from_millis(400));
    let w = x + 5;
    mouse(format!(
        "\x1b[<0;{w};{y}M\x1b[<0;{w};{y}m\x1b[<0;{w};{y}M\x1b[<0;{w};{y}m"
    ));
    mouse(format!("\x1b[<1;{w};{y}M\x1b[<1;{w};{y}m"));
    k.wait_for("the word pasted", || prompt_shows("these"));
}

/// alt+? opens the key menu: the bindings in effect, a config's own `desc`
/// among them. q closes it, and an Alt chord pressed in it still does its job.
#[test]
fn alt_question_mark_shows_the_keys_in_effect() {
    let k = Krax::new("keys");
    let dir = k.root.join("config").join("krax");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("init.lua"),
        r#"local krax = require("krax")
krax.keys["alt+y"] = { krax.action.float.toggle("scratch"), desc = "my-own-scratch" }
krax.keys["alt+x"] = false
"#,
    )
    .unwrap();
    assert!(
        k.run("inner", &["new", "-d", "-s", "work", "--", "/bin/sh"])
            .status
            .success()
    );
    let rt = k.root.join("rt");
    let attach = format!(
        "XDG_RUNTIME_DIR={} exec {BIN} -f -L inner attach -t work",
        rt.display()
    );
    assert!(
        k.run(
            "outer",
            &["new", "-d", "-s", "host", "--", "/bin/sh", "-c", &attach],
        )
        .status
        .success()
    );
    k.wait_for("status bar", || {
        k.screen("outer").lines().any(|l| l.starts_with(" work "))
    });

    assert!(k.run("outer", &["send", "\x1b?"]).status.success());
    k.wait_for("key menu", || {
        let s = k.screen("outer");
        s.contains("─ keys ─") && s.contains("alt+h/j/k/l") && s.contains("focus pane")
    });
    let s = k.screen("outer");
    assert!(!s.contains("close pane"), "alt+x was unbound:\n{s}");
    // G jumps to the end, where floats, sessions and the rest are.
    assert!(k.run("outer", &["send", "G"]).status.success());
    k.wait_for("the end of the menu", || {
        let s = k.screen("outer");
        s.contains("my-own-scratch") && s.contains("alt+d") && s.contains("detach")
    });

    assert!(k.run("outer", &["send", "q"]).status.success());
    k.wait_for("menu closed", || !k.screen("outer").contains("─ keys ─"));

    // An Alt chord in the menu closes it and does what it always does.
    assert!(k.run("outer", &["send", "\x1b?"]).status.success());
    k.wait_for("key menu again", || k.screen("outer").contains("─ keys ─"));
    assert!(k.run("outer", &["send", "\x1bf"]).status.success());
    k.wait_for("scratch float", || {
        let s = k.screen("outer");
        s.contains("─ scratch") && !s.contains("─ keys ─")
    });
}

/// Text copied in scroll mode is what a middle click pastes, the same as
/// text copied with the mouse.
#[test]
fn a_middle_click_pastes_what_scroll_mode_copied() {
    let k = Krax::attached("scrollpaste", "");
    k.pane_types("printf 'grab-%s\\n' me\r");
    k.wait_for("the output", || k.screen("inner").contains("grab-me"));
    // Up from the prompt to the output line, then copy it.
    k.client_types("\x1bu");
    k.wait_for("scroll mode", || k.screen("outer").contains("SCROLL"));
    k.client_types("k");
    k.client_types("Vy");
    k.wait_for("copied", || k.screen("outer").contains("copied"));
    k.client_types("\x1b[<1;1;1M\x1b[<1;1;1m");
    k.wait_for("the paste", || {
        k.screen("inner")
            .lines()
            .any(|l| l.trim_end() == "$ grab-me")
    });
}

fn focused_pane(k: &Krax) -> Value {
    let panes = k.result("inner", "panes", &[]);
    let found = panes
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["focused"] == json!(true));
    found.expect("a focused pane").clone()
}

fn act(k: &Krax, action: Value) {
    k.result("inner", "act", &[action]);
}

/// Panes trade places, layouts turn, and a pane moves between tabs with its
/// program still running.
#[test]
fn panes_swap_rotate_and_move_between_tabs() {
    let k = Krax::attached("moves", "");
    let first = focused_pane(&k)["id"].clone();
    act(&k, json!({ "action": "split", "dir": "right" }));
    let second = focused_pane(&k)["id"].clone();
    assert_ne!(first, second);
    k.pane_types("alive=yes-it-is\r");

    // The client's own keys: ctrl+alt+shift+left (CSI 1;8D) swaps, and
    // focus stays with the moved pane, now on the left.
    k.client_types("\x1b[1;8D");
    k.wait_for("the swap", || {
        act(&k, json!({ "action": "focus", "dir": "right" }));
        let right = focused_pane(&k)["id"].clone();
        act(&k, json!({ "action": "focus", "dir": "left" }));
        right == first
    });
    assert_eq!(focused_pane(&k)["id"], second);

    // Side by side becomes stacked: full width each.
    let narrow = focused_pane(&k)["cols"].as_u64().unwrap();
    act(&k, json!({ "action": "rotate" }));
    assert!(focused_pane(&k)["cols"].as_u64().unwrap() > narrow);

    let tabs = |k: &Krax| k.result("inner", "sessions", &[])[0]["tabs"].clone();
    // Out to a tab of its own (ctrl+alt+right would be "next": none yet).
    act(&k, json!({ "action": "pane.to_tab", "name": "new" }));
    assert_eq!(tabs(&k), json!(2));
    assert_eq!(focused_pane(&k)["id"], second);
    assert_eq!(focused_pane(&k)["tab"], json!(2));

    // And back again (ctrl+alt+left, CSI 1;7D): the empty tab goes.
    k.client_types("\x1b[1;7D");
    k.wait_for("the tab to go", || tabs(&k) == json!(1));
    assert_eq!(focused_pane(&k)["id"], second);
    assert_eq!(k.result("inner", "panes", &[]).as_array().unwrap().len(), 2);

    // The same shell all along.
    k.pane_types("echo still-$alive\r");
    k.wait_for("the shell to answer", || {
        k.screen("inner").contains("still-yes-it-is")
    });
}

/// New panes get the environment of the client that attached last, not the
/// one the server happened to start in; panes already running keep theirs.
#[test]
fn attaching_refreshes_the_environment_of_new_panes() {
    let k = Krax::new("env");
    let bin = k.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let tool = bin.join("only-in-client-path");
    std::fs::write(&tool, "#!/bin/sh\necho found-it; exec sleep 60\n").unwrap();
    std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    // Bigger than an API request may be, as a nix shell's can get.
    let big = "x".repeat(100_000);

    let new = ["new", "-d", "-s", "work", "--", "/bin/sh"];
    let started = k.cmd("inner").env("WHO", "first").args(new).status();
    assert!(started.unwrap().success());
    // A session made on a running server has its own environment too.
    let other = ["new", "-d", "-s", "other", "--", "/bin/sh"];
    let started = k.cmd("inner").env("WHO", "third").args(other).status();
    assert!(started.unwrap().success());

    let attach = format!(
        "export WHO=second BIG={big} PATH={}:$PATH XDG_RUNTIME_DIR={}; exec {BIN} -f -L inner attach -t work",
        bin.display(),
        k.root.join("rt").display()
    );
    let host = ["new", "-d", "-s", "host", "--", "/bin/sh", "-c", &attach];
    assert!(k.run("outer", &host).status.success());
    k.wait_for("client attached", || {
        k.result("inner", "session", &[json!("work")])["attached"] == json!(1)
    });

    k.pane_types("echo old-$WHO\r");
    k.wait_for("the old pane", || k.screen("inner").contains("old-first"));
    act(&k, json!({ "action": "split", "dir": "down" }));
    k.pane_types("echo new-$WHO-${#BIG}-$KRAX_SESSION; pwd; echo $PWD\r");
    k.wait_for("the new pane", || {
        k.screen("inner").contains("new-second-100000-work")
    });

    // A command is looked up in that PATH as well.
    assert!(
        k.run("inner", &["float", "--", "only-in-client-path"])
            .status
            .success()
    );
    k.wait_for("the float's program", || {
        k.screen("inner").contains("found-it")
    });
}

/// Scroll mode searches the whole history and copies exactly what is marked.
#[test]
fn scroll_mode_searches_and_copies_words() {
    let k = Krax::attached("search", "");
    k.pane_types("printf 'path is %s now\\n' /srv/needle-dir; seq 200\r");
    k.wait_for("the numbers", || k.screen("inner").contains("200\n"));
    assert!(!k.screen("inner").contains("path is /srv"), "scrolled away");

    k.client_types("\x1bu?NEEDLE\r");
    k.wait_for("a miss to be reported", || {
        k.screen("outer").contains("not found: NEEDLE")
    });
    k.client_types("?needle\r");
    k.wait_for("the match", || {
        k.screen("outer").contains("path is /srv/needle-dir now")
    });

    // On "needle": mark to the end of the next word but one, "needle-dir".
    k.client_types("veeey");
    k.wait_for("copied", || k.screen("outer").contains("copied"));
    k.client_types("\x1b[<1;1;1M\x1b[<1;1;1m");
    k.wait_for("the paste", || {
        k.screen("inner")
            .lines()
            .any(|l| l.trim_end() == "$ needle-dir")
    });
}

/// With `take_drag`, dragging in a program that asked for the mouse selects
/// text, and a plain click still reaches it, press and release together.
#[test]
fn take_drag_selects_in_a_mouse_program_and_leaves_it_the_clicks() {
    let k = Krax::attached("takedrag", "krax.selection = { take_drag = true }");
    // Ask for SGR drag reports, then show what arrives.
    k.pane_types("clear; printf 'grab this\\n\\033[?1002h\\033[?1006h'; stty -echo; cat -v\r");
    k.wait_for("the program", || {
        k.screen("outer")
            .lines()
            .next()
            .is_some_and(|l| l.trim_end() == "grab this")
    });
    std::thread::sleep(Duration::from_millis(200));
    k.client_types("\x1b[<0;1;1M\x1b[<32;3;1M\x1b[<32;4;1M\x1b[<0;4;1m");
    k.wait_for("copied", || k.screen("outer").contains("copied"));
    k.client_types("\x1b[<0;6;1M\x1b[<0;6;1m\n");
    k.wait_for("the click", || {
        k.screen("inner").contains("^[[<0;6;1M^[[<0;6;1m")
    });
    let seen = k.screen("inner");
    assert!(!seen.contains("[<32;"), "no drag reached it: {seen}");
    assert_eq!(seen.matches("[<0;").count(), 2, "just the click: {seen}");
}

#[test]
fn closing_can_ask_first() {
    let k = Krax::attached("confirm", "krax.confirm_close = true");
    let panes = |k: &Krax| k.result("inner", "panes", &[]).as_array().unwrap().len();
    act(&k, json!({ "action": "split", "dir": "right" }));
    assert_eq!(panes(&k), 2);
    k.client_types("\x1bx");
    k.wait_for("the question", || {
        k.screen("outer").contains("close sh? (y/n)")
    });
    k.client_types("n");
    k.wait_for("the question to go", || {
        !k.screen("outer").contains("(y/n)")
    });
    assert_eq!(panes(&k), 2);
    k.client_types("\x1bx");
    k.wait_for("the question", || k.screen("outer").contains("(y/n)"));
    k.client_types("y");
    k.wait_for("the pane to close", || panes(&k) == 1);
}

/// A program's hyperlinks (OSC 8) reach the terminal krax runs in.
#[test]
fn hyperlinks_reach_the_outer_terminal() {
    let k = Krax::attached("links", "");
    k.pane_types(
        "printf '\\033]8;;https://krax.test/page\\033\\\\click%s\\033]8;;\\033\\\\\\n' -me\r",
    );
    k.wait_for("the link's text", || k.screen("outer").contains("click-me"));
    let vt = k.result("outer", "screen_text", &[json!({ "format": "vt" })]);
    let vt = vt.as_str().unwrap();
    assert!(vt.contains("https://krax.test/page"), "{vt:?}");
}

/// A `per_git` float is one program for a whole working tree, started at its
/// root, and a float's `env` reaches its program.
#[test]
fn per_git_floats_belong_to_the_repository() {
    let k = Krax::attached(
        "pergit",
        "krax.floats.agent = { command = 'echo in $PWD as $WHO with $TERM; exec sleep 60', \
         per_git = true, env = { WHO = 'agent', TERM = 'mine' }, animate = false }",
    );
    for d in ["repo/.git", "repo/src/deep", "tree/sub", "plain"] {
        std::fs::create_dir_all(k.root.join(d)).unwrap();
    }
    // A linked worktree's .git is a file.
    std::fs::write(k.root.join("tree/.git"), "gitdir: elsewhere\n").unwrap();

    // Go somewhere in the tiled pane, toggle the float up, and say which
    // float that is and what it shows.
    let visit = |dir: &str| {
        let to = k.root.join(dir);
        let shell = k.result("inner", "panes", &[])[0]["id"].clone();
        let cd = format!("cd {}\r", to.display());
        assert!(
            k.run("inner", &["send", "-p", &shell.to_string(), &cd])
                .status
                .success()
        );
        k.wait_for("the cd", || {
            k.result("inner", "pane", std::slice::from_ref(&shell))["cwd"]
                == json!(to.to_str().unwrap())
        });
        k.result("inner", "float_show", &[json!("agent")]);
        // The path may wrap.
        let text = || k.screen("inner").replace('\n', "");
        k.wait_for("the float", || text().contains("as agent with mine"));
        let seen = (focused_pane(&k)["id"].clone(), text());
        k.result("inner", "float_hide", &[json!("agent")]);
        seen
    };
    let (root, text) = visit("repo");
    let at = |d: &str| format!("in {} as", k.root.join(d).display());
    assert!(text.contains(&at("repo")), "{text}");
    let (deep, _) = visit("repo/src/deep");
    assert_eq!(root, deep, "the same float all over the repository");
    let (tree, text) = visit("tree/sub");
    assert_ne!(root, tree);
    assert!(text.contains(&at("tree")), "{text}");
    let (plain, text) = visit("plain");
    assert!(plain != root && plain != tree);
    assert!(text.contains(&at("plain")), "{text}");

    // Ad-hoc floats take variables on the command line.
    let run = |args: &[&str]| k.run("inner", args).status.code();
    let sh = ["--", "/bin/sh", "-c", "exit $CODE"];
    assert_eq!(
        run(&[&["float", "--wait", "-e", "CODE=7"], &sh[..]].concat()),
        Some(7)
    );
    assert_eq!(
        run(&[&["float", "-e", "KRAX_PANE=7"], &sh[..]].concat()),
        Some(2)
    );
}

/// Folder names are not trusted: `krax ls` prints them without their escapes.
#[test]
fn a_folder_name_cannot_send_escapes_through_ls() {
    let k = Krax::new("lsname");
    let dir = k.root.join("x\x1b]52;c;QQ==\x07y");
    std::fs::create_dir_all(&dir).unwrap();
    let new = ["new", "-d", "-s", "work", "-c", dir.to_str().unwrap()];
    assert!(k.run("main", &new).status.success());
    let ls = String::from_utf8(k.run("main", &["ls"]).stdout).unwrap();
    assert!(
        ls.contains("]52;c;QQ==") && !ls.contains(['\x1b', '\x07']),
        "{ls:?}"
    );
}

/// A socket directory others can write to may hold someone else's server.
#[test]
fn a_shared_socket_directory_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let k = Krax::new("shareddir");
    let dir = k.root.join("rt/krax");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    let trap = std::os::unix::net::UnixListener::bind(dir.join("main.sock")).unwrap();
    trap.set_nonblocking(true).unwrap();
    let out = k.run("main", &["new", "-d", "-s", "work"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("written to by other users"), "{err}");
    assert!(trap.accept().is_err(), "nothing connected to it");
}

/// The server can't be dumped or debugged; the programs in its panes can.
#[test]
fn the_servers_memory_is_private() {
    let k = Krax::new("memory");
    let core = "ulimit -c; exec sleep 60";
    let new = ["new", "-d", "-s", "work", "--", "/bin/sh", "-c", core];
    assert!(k.run("main", &new).status.success());
    let log = std::fs::read_to_string(k.root.join("state/krax/server-main.log")).unwrap();
    let pid = log
        .split("(pid ")
        .nth(1)
        .unwrap()
        .split(')')
        .next()
        .unwrap();
    if unsafe { libc::geteuid() } != 0 {
        assert!(std::fs::read(format!("/proc/{pid}/environ")).is_err());
    }
    let ours = Command::new("/bin/sh")
        .args(["-c", "ulimit -c"])
        .output()
        .unwrap();
    let ours = String::from_utf8(ours.stdout).unwrap().trim().to_string();
    k.wait_for("the pane's own limit", || k.screen("main").trim() == ours);
}

/// The directory krax is started in has no say in what the config loads.
#[test]
fn modules_are_not_loaded_from_the_current_directory() {
    let k = Krax::new("modules");
    std::fs::write(k.root.join("planted.lua"), "error('planted ran')").unwrap();
    let conf = k.root.join("config/krax");
    std::fs::create_dir_all(conf.join("lua")).unwrap();
    std::fs::write(conf.join("lua/mine.lua"), "return 1").unwrap();
    std::fs::write(
        conf.join("init.lua"),
        "require('mine')\nlocal ok, why = pcall(require, 'planted')\n\
         assert(not ok and why:find('not found'), why)\n",
    )
    .unwrap();
    let out = k.run("main", &["config", "check"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");

    // A config named relative to it still finds its own modules.
    let out = k
        .cmd("main")
        .current_dir(&conf)
        .args(["config", "check", "init.lua"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");

    // Nor is ./.config used for want of a home.
    let out = k
        .cmd("main")
        .env_remove("HOME")
        .env_remove("XDG_CONFIG_HOME")
        .current_dir(k.root.join("config"))
        .args(["config", "check"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(!said.contains("ok: .config"), "{said}");
}

#[test]
fn the_log_is_ours_alone() {
    use std::os::unix::fs::PermissionsExt;
    let k = Krax::new("log");
    let mode = |p: &str| {
        let meta = std::fs::metadata(k.root.join(p)).unwrap();
        meta.permissions().mode() & 0o777
    };
    let log = "state/krax/server-main.log";
    std::fs::create_dir_all(k.root.join("state/krax")).unwrap();
    std::fs::write(k.root.join(log), "old\n").unwrap();
    for (p, m) in [("state/krax", 0o755), (log, 0o644)] {
        std::fs::set_permissions(k.root.join(p), std::fs::Permissions::from_mode(m)).unwrap();
    }
    assert!(k.run("main", &["new", "-d", "-s", "work"]).status.success());
    k.wait_for("the log", || {
        std::fs::read_to_string(k.root.join(log))
            .unwrap()
            .contains("listening")
    });
    assert_eq!((mode("state/krax"), mode(log)), (0o700, 0o600));
}

/// `krax <folder>` goes by the folder itself, not just by its name.
#[test]
fn a_folder_argument_opens_that_folders_session() {
    let k = Krax::new("folder");
    for d in ["a/api", "b/api"] {
        std::fs::create_dir_all(k.root.join(d)).unwrap();
    }
    std::os::unix::fs::symlink(k.root.join("a/api"), k.root.join("link")).unwrap();
    // Open `args` from `dir`, and say which session that attached to.
    let open = |dir: &str, args: &str| {
        let cmd = format!(
            "cd {}; XDG_RUNTIME_DIR={} exec {BIN} -f -L inner {args}",
            k.root.join(dir).display(),
            k.root.join("rt").display()
        );
        let new = ["new", "-d", "-s", "host", "--", "/bin/sh", "-c", &cmd];
        assert!(k.run("outer", &new).status.success());
        let mut found = Value::Null;
        k.wait_for("a client", || {
            let r = k.api("inner", "sessions", &[]);
            let all = r["result"][0].as_array().cloned().unwrap_or_default();
            found = all
                .into_iter()
                .find(|s| s["attached"] == json!(1))
                .unwrap_or_default();
            !found.is_null()
        });
        let _ = k.run("outer", &["kill-server"]);
        k.wait_for("the client to go", || {
            let all = k.result("inner", "sessions", &[]);
            all.as_array()
                .unwrap()
                .iter()
                .all(|s| s["attached"] == json!(0))
                && k.api("outer", "sessions", &[])["ok"] == json!(false)
        });
        (found["name"].clone(), found["cwd"].clone())
    };
    let at = |d: &str| json!(k.root.join(d).canonicalize().unwrap().to_str().unwrap());

    let first = open(".", "a/api");
    assert_eq!(first, (json!("api"), at("a/api")));
    let second = open(".", "b/api/");
    assert_ne!(second.0, first.0, "another folder of the same name");
    assert_eq!(second.1, at("b/api"));

    assert_eq!(open(".", "link"), first);
    assert_eq!(open("b/api", ""), second, "no argument: the current folder");
    assert_eq!(open("b/api", "."), second);
    assert_eq!(open("b/api", "../../a/api"), first);
    let all = k.result("inner", "sessions", &[]);
    assert_eq!(all.as_array().unwrap().len(), 2, "{all}");

    // Commands still win, and typos are explained.
    assert!(k.run("inner", &["ls"]).status.success());
    let out = k.run("inner", &["atach"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("no folder or command named 'atach'"), "{err}");
    assert!(!k.run("inner", &["a/api", "ls"]).status.success());
}

/// A program that dies in the middle of a batched redraw doesn't leave its
/// pane frozen.
#[test]
fn an_unfinished_redraw_is_shown_in_the_end() {
    let k = Krax::attached("hold", "");
    // The marker is put together by printf: only its output has it whole.
    k.pane_types("clear; printf '\\033[?2026h%s-%s' half done; sleep 60\r");
    k.wait_for("the program to draw", || {
        k.screen("inner").contains("half-done")
    });
    assert!(
        !k.screen("outer").contains("half-done"),
        "held back at first"
    );
    k.wait_for("it to show", || k.screen("outer").contains("half-done"));
}

/// `krax cd` moves the session: what is opened next starts in the new
/// folder, also from a pane whose shell is still in the old one.
#[test]
fn a_session_can_change_its_folder() {
    let k = Krax::attached(
        "chdir",
        "krax.floats.tool = { command = '/bin/sh', per_cwd = true, animate = false }",
    );
    for d in ["one", "two", "three"] {
        std::fs::create_dir_all(k.root.join(d)).unwrap();
    }
    let at = |d: &str| json!(k.root.join(d).canonicalize().unwrap().to_str().unwrap());
    let cwd = || k.result("inner", "session", &[])["cwd"].clone();
    let pane_in = |d: &str| {
        k.wait_for(d, || focused_pane(&k)["cwd"] == at(d));
    };
    let toggle = json!({ "__krax_action": "float.toggle", "name": "tool" });
    let tab = json!({ "__krax_action": "tab.new" });

    act(&k, toggle.clone());
    pane_in(".");
    act(&k, toggle.clone());

    // From the pane's own shell, which stays where it is.
    k.pane_types(&format!("{BIN} -L inner cd one\r"));
    k.wait_for("the new folder", || cwd() == at("one"));
    pane_in(".");
    act(&k, toggle.clone());
    pane_in("one");
    act(&k, toggle);
    act(&k, tab.clone());
    pane_in("one");

    // A pane that goes elsewhere afterwards counts again.
    k.pane_types("cd ../three\r");
    pane_in("three");
    act(&k, tab.clone());
    pane_in("three");

    // The prompt starts from the pane's folder.
    k.client_types("\x1bD");
    k.wait_for("the prompt", || {
        k.screen("outer").contains("session folder:")
    });
    k.client_types("\x15../two\r");
    k.wait_for("the folder from the prompt", || cwd() == at("two"));
    act(&k, tab);
    pane_in("two");

    let out = k.run("inner", &["cd", "nowhere"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot open"));
    assert_eq!(cwd(), at("two"));
    assert!(k.run("inner", &["cd", "-t", "work"]).status.success());
    assert_eq!(cwd(), at("."));
}

/// With `krax shell-init` the shell goes along with `krax cd`, and a pane
/// that later returns to its old folder is really there again.
#[test]
fn the_shell_follows_krax_cd() {
    let k = Krax::attached("shellinit", "");
    std::fs::create_dir_all(k.root.join("new one")).unwrap();
    let at = |d: &str| json!(k.root.join(d).canonicalize().unwrap().to_str().unwrap());
    let cwd = || k.result("inner", "session", &[])["cwd"].clone();
    let pane_in = |d: &str| k.wait_for(d, || focused_pane(&k)["cwd"] == at(d));

    let bin = std::path::Path::new(BIN).parent().unwrap().display();
    k.pane_types(&format!("PATH={bin}:$PATH exec bash --norc --noprofile\r"));
    k.wait_for("bash", || focused_pane(&k)["process"] == json!("bash"));
    k.pane_types("eval \"$(krax shell-init)\"\r");
    k.pane_types("krax cd 'new one' -L inner\r");
    pane_in("new one");
    assert_eq!(cwd(), at("new one"));

    // A folder that isn't there moves neither; another session, not the shell.
    k.pane_types("krax cd nowhere -L inner; echo failed=$?\r");
    k.wait_for("the error", || k.screen("inner").contains("failed=1"));
    k.pane_types("krax cd .. -t work -L inner; echo other=$?\r");
    k.wait_for("-t", || k.screen("inner").contains("other=0"));
    assert_eq!(cwd(), at("."));
    pane_in("new one");

    // Left behind, away and back: its own folder counts.
    k.pane_types("builtin cd /\r");
    k.wait_for("/", || focused_pane(&k)["cwd"] == json!("/"));
    std::thread::sleep(Duration::from_millis(2500));
    k.pane_types("builtin cd -\r");
    pane_in("new one");
    act(&k, json!({ "__krax_action": "tab.new" }));
    pane_in("new one");
}
