//! Issue #24: a daemon left running from another tu version (e.g. across
//! `tu self update`) is restarted when idle, and warned about when it has
//! sessions. Fake daemons stand in for the other version, so the test does
//! not need a second tu build.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn tu(runtime_dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tu"))
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .args(args)
        .output()
        .expect("failed to run tu")
}

/// Stops any real daemon the test started and removes the runtime dir, even
/// when an assertion panics mid-test.
struct DaemonGuard(PathBuf);

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = tu(&self.0, &["daemon", "stop"]);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn runtime_dir(tag: &str) -> (PathBuf, DaemonGuard) {
    // Short: Unix socket paths are capped at ~108 chars.
    let dir = PathBuf::from(format!("/tmp/tu-ver-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    (dir.clone(), DaemonGuard(dir))
}

/// A fake daemon on `dir`'s socket. `reply` maps a request type to the JSON
/// response; a request it answers with `{"type":"Ok"}` to a shutdown makes
/// the fake go away like a real daemon (socket and pid file removed).
fn fake_daemon(dir: &Path, reply: fn(&str) -> String) {
    let sock = dir.join("tu.sock");
    let pid = dir.join("tu.pid");
    let listener = UnixListener::bind(&sock).unwrap();
    // A live pid: this test process.
    std::fs::write(&pid, std::process::id().to_string()).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            let kind = req["type"].as_str().unwrap().to_string();
            let resp = reply(&kind);
            let shutdown = kind.starts_with("Shutdown") && resp == r#"{"type":"Ok"}"#;
            if shutdown {
                let _ = std::fs::remove_file(&sock);
                let _ = std::fs::remove_file(&pid);
            }
            writeln!(stream, "{resp}").unwrap();
            if shutdown {
                return;
            }
        }
    });
}

const ONE_SESSION: &str = r#"{"type":"SessionList","sessions":[{"name":"busy","pid":1,"alive":true,"exit_code":null,"size":{"cols":80,"rows":24}}]}"#;

fn invalid(kind: &str) -> String {
    format!(r#"{{"type":"Error","message":"Invalid request: unknown variant `{kind}`"}}"#)
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn busy_daemon_from_another_version_is_kept_and_warned_about() {
    let (dir, _guard) = runtime_dir("busy");
    fake_daemon(&dir, |kind| match kind {
        "Version" => r#"{"type":"Version","version":"0.0.1"}"#.into(),
        "ShutdownIfIdle" => r#"{"type":"Busy","sessions":2}"#.into(),
        "List" => ONE_SESSION.into(),
        other => invalid(other),
    });
    let out = tu(&dir, &["list"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("still running tu 0.0.1"), "{err}");
    assert!(err.contains("2 session(s)"), "{err}");
    // The request itself still went to the running daemon.
    assert!(String::from_utf8_lossy(&out.stdout).contains("busy"));
}

#[test]
fn busy_daemon_from_before_the_handshake_is_kept_and_warned_about() {
    let (dir, _guard) = runtime_dir("oldbusy");
    fake_daemon(&dir, |kind| match kind {
        "List" => ONE_SESSION.into(),
        other => invalid(other),
    });
    let out = tu(&dir, &["list"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("still running an older tu"), "{err}");
    assert!(err.contains("1 session(s)"), "{err}");
}

#[test]
fn idle_daemon_from_another_version_is_restarted() {
    for (tag, reply) in [
        (
            "idle",
            (|kind: &str| match kind {
                "Version" => r#"{"type":"Version","version":"0.0.1"}"#.into(),
                "ShutdownIfIdle" => r#"{"type":"Ok"}"#.into(),
                other => invalid(other),
            }) as fn(&str) -> String,
        ),
        ("oldidle", |kind: &str| match kind {
            "List" => r#"{"type":"SessionList","sessions":[]}"#.into(),
            "Shutdown" => r#"{"type":"Ok"}"#.into(),
            other => invalid(other),
        }),
    ] {
        let (dir, _guard) = runtime_dir(tag);
        fake_daemon(&dir, reply);
        let out = tu(&dir, &["list"]);
        assert!(out.status.success(), "{tag}: {}", stderr(&out));
        assert!(
            stderr(&out).contains("restarted the idle daemon"),
            "{tag}: {}",
            stderr(&out)
        );
        // A real daemon of this build now serves.
        let status = tu(&dir, &["daemon", "status"]);
        let text = String::from_utf8_lossy(&status.stdout);
        assert!(
            text.contains(&format!("tu {}", env!("CARGO_PKG_VERSION"))),
            "{tag}: {text}"
        );
        assert!(!text.contains("It is not this tu"), "{tag}: {text}");
    }
}
