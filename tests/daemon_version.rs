//! Issue #24: a daemon left running from an older tu version (e.g. across
//! `tu self update`) is restarted when idle and warned about when it has
//! sessions; a newer one is never downgraded, and a dev build never restarts
//! a daemon. Fake daemons stand in for other versions, and `TU_DEBUG_VERSION`
//! (debug builds only) makes this build a given release.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Run this build of tu as `version` (`None`: a dev build, 0.0.0).
fn tu_as(runtime_dir: &Path, version: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tu"));
    cmd.env("XDG_RUNTIME_DIR", runtime_dir).args(args);
    match version {
        Some(v) => cmd.env("TU_DEBUG_VERSION", v),
        None => cmd.env_remove("TU_DEBUG_VERSION"),
    };
    cmd.output().expect("failed to run tu")
}

/// This build, as release 1.0.0.
fn tu(runtime_dir: &Path, args: &[&str]) -> Output {
    tu_as(runtime_dir, Some("1.0.0"), args)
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
/// the fake go away like a real daemon (socket and pid file removed). Returns
/// the request types it received.
fn fake_daemon(dir: &Path, reply: fn(&str) -> String) -> Arc<Mutex<Vec<String>>> {
    let sock = dir.join("tu.sock");
    let pid = dir.join("tu.pid");
    let listener = UnixListener::bind(&sock).unwrap();
    // A live pid: this test process.
    std::fs::write(&pid, std::process::id().to_string()).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut line = String::new();
            // Connect-only probes (is the socket serving?) send nothing.
            if BufReader::new(&stream).read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            let kind = req["type"].as_str().unwrap().to_string();
            log.lock().unwrap().push(kind.clone());
            let resp = reply(&kind);
            let shutdown = kind.starts_with("Shutdown") && resp == r#"{"type":"Ok"}"#;
            if shutdown {
                let _ = std::fs::remove_file(&sock);
                let _ = std::fs::remove_file(&pid);
            }
            let _ = writeln!(stream, "{resp}");
            if shutdown {
                return;
            }
        }
    });
    seen
}

const ONE_SESSION: &str = r#"{"type":"SessionList","sessions":[{"name":"busy","pid":1,"alive":true,"exit_code":null,"size":{"cols":80,"rows":24}}]}"#;
const NO_SESSIONS: &str = r#"{"type":"SessionList","sessions":[]}"#;

/// Wait until a single `tu daemon start` process serves `dir` (Linux; a
/// short sleep elsewhere): a transient starter exits once it sees the
/// daemon serving.
fn wait_for_one_daemon(dir: &Path) {
    #[cfg(target_os = "linux")]
    {
        let want = format!("XDG_RUNTIME_DIR={}", dir.display());
        let count = || {
            std::fs::read_dir("/proc")
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    let p = e.path();
                    let cmd = std::fs::read(p.join("cmdline")).unwrap_or_default();
                    let env = std::fs::read(p.join("environ")).unwrap_or_default();
                    let args: Vec<&[u8]> = cmd.split(|b| *b == 0).collect();
                    args.windows(2)
                        .any(|w| w == [&b"daemon"[..], &b"start"[..]])
                        && env.split(|b| *b == 0).any(|v| v == want.as_bytes())
                })
                .count()
        };
        for _ in 0..500 {
            if count() <= 1 {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("more than one daemon process for {}", dir.display());
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn invalid(kind: &str) -> String {
    format!(r#"{{"type":"Error","message":"Invalid request: unknown variant `{kind}`"}}"#)
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn busy_older_daemon_is_kept_and_warned_about() {
    let (dir, _guard) = runtime_dir("busy");
    fake_daemon(&dir, |kind| match kind {
        "Version" => r#"{"type":"Version","version":"0.9.0"}"#.into(),
        "ShutdownIfIdle" => r#"{"type":"Busy","sessions":2}"#.into(),
        "List" => ONE_SESSION.into(),
        other => invalid(other),
    });
    let out = tu(&dir, &["list"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("still running tu 0.9.0"), "{err}");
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
fn idle_older_daemon_is_restarted() {
    for (tag, reply) in [
        (
            "idle",
            (|kind: &str| match kind {
                "Version" => r#"{"type":"Version","version":"0.9.0"}"#.into(),
                "ShutdownIfIdle" => r#"{"type":"Ok"}"#.into(),
                other => invalid(other),
            }) as fn(&str) -> String,
        ),
        ("oldidle", |kind: &str| match kind {
            "List" => NO_SESSIONS.into(),
            "Shutdown" => r#"{"type":"Ok"}"#.into(),
            other => invalid(other),
        }),
    ] {
        let (dir, _guard) = runtime_dir(tag);
        fake_daemon(&dir, reply);
        let out = tu(&dir, &["list"]);
        assert!(out.status.success(), "{tag}: {}", stderr(&out));
        assert!(
            stderr(&out).contains("restarting the idle daemon"),
            "{tag}: {}",
            stderr(&out)
        );
        // A real daemon of this build now serves.
        let status = tu(&dir, &["daemon", "status"]);
        let text = String::from_utf8_lossy(&status.stdout);
        assert!(text.contains("tu 1.0.0"), "{tag}: {text}");
        assert!(!text.contains("It is"), "{tag}: {text}");
    }
}

#[test]
fn newer_daemon_is_never_downgraded_and_dev_builds_restart_nothing() {
    // A daemon newer than the client, and an older one asked by a dev build:
    // neither is restarted (no ShutdownIfIdle) nor warned about, and the
    // request is served by it.
    for (tag, client, daemon) in [("newer", Some("1.0.0"), "2.0.0"), ("dev", None, "0.9.0")] {
        let (dir, _guard) = runtime_dir(tag);
        let seen = fake_daemon(
            &dir,
            match daemon {
                "2.0.0" => |kind: &str| match kind {
                    "Version" => r#"{"type":"Version","version":"2.0.0"}"#.into(),
                    "List" => ONE_SESSION.into(),
                    _ => r#"{"type":"Ok"}"#.into(),
                },
                _ => |kind: &str| match kind {
                    "Version" => r#"{"type":"Version","version":"0.9.0"}"#.into(),
                    "List" => ONE_SESSION.into(),
                    _ => r#"{"type":"Ok"}"#.into(),
                },
            },
        );
        let out = tu_as(&dir, client, &["list"]);
        assert!(out.status.success(), "{tag}: {}", stderr(&out));
        assert_eq!(stderr(&out), "", "{tag}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("busy"),
            "{tag}"
        );
        assert_eq!(*seen.lock().unwrap(), ["Version", "List"], "{tag}");
    }
}

#[test]
fn two_versions_in_parallel_converge_without_failures() {
    // Clients of an older and a newer release, interleaved: the older never
    // restarts the newer's daemon, so no command fails and the daemon ends up
    // on the newer version (#24 review: each used to restart the other's).
    let (dir, _guard) = runtime_dir("mixed");
    let clients: Vec<_> = ["1.0.0", "1.1.0"]
        .into_iter()
        .map(|v| {
            let dir = dir.clone();
            std::thread::spawn(move || {
                for i in 0..15 {
                    let name = format!("s{v}-{i}");
                    for args in [
                        vec!["list"],
                        vec!["run", "--name", &name, "--", "cat"],
                        vec!["kill", "--name", &name],
                    ] {
                        let out = tu_as(&dir, Some(v), &args);
                        assert!(out.status.success(), "{v} {args:?}: {}", stderr(&out));
                    }
                }
            })
        })
        .collect();
    for c in clients {
        c.join().unwrap();
    }
    // The newer client finds the daemon idle now, at the latest.
    assert!(tu_as(&dir, Some("1.1.0"), &["list"]).status.success());
    let status = tu_as(&dir, Some("1.1.0"), &["daemon", "status"]);
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(text.contains("tu 1.1.0"), "{text}");
}

#[test]
fn a_deleted_socket_is_rebound_and_sessions_survive() {
    // A daemon whose socket file vanished (by hand, a /tmp cleaner) used to
    // stay alive unreachable, holding the daemon lock: every later command
    // failed (#24 review). It now binds the socket again within a second.
    let (dir, _guard) = runtime_dir("rebind");
    assert!(tu(&dir, &["run", "--name", "keep", "--", "cat"])
        .status
        .success());
    std::fs::remove_file(dir.join("tu.sock")).unwrap();
    let out = tu(&dir, &["list"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(String::from_utf8_lossy(&out.stdout).contains("keep"));
    // And `daemon stop` still finds and stops it, socket or not. (First let
    // the starter that `list` spawned while the socket was gone exit: it
    // waits for the lock, and would take over once `stop` frees it.)
    wait_for_one_daemon(&dir);
    std::fs::remove_file(dir.join("tu.sock")).unwrap();
    let out = tu(&dir, &["daemon", "stop"]);
    assert!(out.status.success(), "{}", stderr(&out));
    std::thread::sleep(Duration::from_millis(100));
    let out = tu(&dir, &["daemon", "status"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("not running"));
}

#[test]
fn older_clients_survive_an_upgrade_restart() {
    // A newer client restarting an idle older daemon while clients of the
    // older version use it: queued requests are answered SHUTTING_DOWN and
    // retried on a fresh daemon, never dropped (#24 review: 7 of 300 older
    // clients failed with "connection reset").
    let (dir, _guard) = runtime_dir("drain");
    for round in 0..4 {
        assert!(tu_as(&dir, Some("1.0.0"), &["list"]).status.success());
        let clients: Vec<_> = (0..16)
            .map(|i| {
                let dir = dir.clone();
                let v = if i % 2 == 0 { "1.0.0" } else { "1.1.0" };
                std::thread::spawn(move || {
                    let out = tu_as(&dir, Some(v), &["list"]);
                    assert!(out.status.success(), "round {round}, {v}: {}", stderr(&out));
                })
            })
            .collect();
        for c in clients {
            c.join().unwrap();
        }
        assert!(tu_as(&dir, Some("1.1.0"), &["daemon", "stop"])
            .status
            .success());
    }
}

#[test]
fn a_daemon_without_its_pid_file_is_still_upgraded() {
    // With the pid file gone the version check used to be skipped, so the
    // daemon was never upgraded (#24 review). It's found by its socket now,
    // and it restores its pid file.
    let (dir, _guard) = runtime_dir("nopid");
    assert!(tu_as(&dir, Some("0.9.0"), &["list"]).status.success());
    std::fs::remove_file(dir.join("tu.pid")).unwrap();
    let out = tu(&dir, &["list"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("restarting the idle daemon"),
        "{}",
        stderr(&out)
    );
    let status = tu(&dir, &["daemon", "status"]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("tu 1.0.0"));
    // A deleted pid file is written again within a second.
    std::fs::remove_file(dir.join("tu.pid")).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(dir.join("tu.pid").exists());
}
