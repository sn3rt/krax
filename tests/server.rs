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

    // alt+q detaches; the session keeps running.
    assert!(k.run("outer", &["send", "\x1bq"]).status.success());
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
