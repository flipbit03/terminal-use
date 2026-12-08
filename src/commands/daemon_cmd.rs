use std::os::unix::fs::OpenOptionsExt;

use anyhow::{Context, Result};
use nix::fcntl::{Flock, FlockArg};

use crate::daemon::protocol::{Request, Response};
use crate::daemon::server;

/// Take the daemon lock: an exclusive `flock` on `tu.lock` that a daemon
/// holds for its whole life, so only one daemon serves a socket path.
/// Without it, clients that find no daemon at once each spawn one; every one
/// binds the socket path in turn and all but the last are orphaned until
/// their idle timeout. `None`: another daemon is serving, so don't start.
async fn lock_daemon() -> Result<Option<Flock<std::fs::File>>> {
    let path = server::lock_path();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    // Held by a daemon that is starting up (socket not bound yet) or tearing
    // down (socket already unlinked): wait for either outcome.
    for _ in 0..300 {
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => return Ok(Some(lock)),
            Err((f, _)) => file = f,
        }
        if server::socket_path().exists() {
            return Ok(None);
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    anyhow::bail!("another daemon holds {} and is not serving", path.display())
}

pub async fn start() -> Result<()> {
    let Some(_lock) = lock_daemon().await? else {
        println!("Daemon is already running.");
        return Ok(());
    };
    // A daemon from before the lock (or one whose pid file outlived it).
    if server::is_daemon_running() {
        if server::socket_path().exists() {
            println!("Daemon is already running.");
            return Ok(());
        }
        // Pid alive but no socket: a daemon is mid-teardown (the socket is
        // unlinked before the process exits). Wait briefly for it to die
        // instead of refusing to start — otherwise a concurrent client's
        // ensure_daemon spawn lands here, exits without binding, and the
        // client fails with "daemon did not start in time". If the pid never
        // dies it was reused by an unrelated process (stale pid file);
        // proceed anyway — run_daemon overwrites the pid file.
        for _ in 0..200 {
            if !server::is_daemon_running() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
    // Run in foreground (this is called by the background spawn), holding
    // the lock until the process exits.
    server::run_daemon().await
}

pub async fn stop() -> Result<()> {
    if !server::is_daemon_running() {
        println!("Daemon is not running.");
        return Ok(());
    }

    match server::send_request(&Request::Shutdown).await {
        Ok(Response::Error { message }) => anyhow::bail!("{message}"),
        // Daemon acknowledged — wait for it to actually die below.
        Ok(_) => {}
        Err(_) => {
            // Connect/read failed. If the socket is gone there is no daemon to
            // talk to: either it already tore down, or the pid file is stale
            // (daemon SIGKILLed, pid since reused by an unrelated process) —
            // in which case polling that pid would spin 2s and fail. Clean up
            // and report stopped; the daemon-side guard means a still-dying
            // daemon won't clobber files created after this.
            if !server::socket_path().exists() {
                let _ = std::fs::remove_file(server::pid_path());
                println!("Daemon stopped.");
                return Ok(());
            }
            // Socket still present: connection was likely torn down by the
            // shutdown itself — fall through and wait for the pid to die.
        }
    }

    // Wait until the pid is gone so chains like `tu daemon stop && tu run ...`
    // can never reach the dying daemon.
    if server::wait_for_daemon_exit().await {
        println!("Daemon stopped.");
        return Ok(());
    }
    anyhow::bail!("daemon acknowledged shutdown but did not exit within 2s")
}

pub async fn status() -> Result<()> {
    if server::is_daemon_running() {
        let pid_file = server::pid_path();
        let pid = std::fs::read_to_string(&pid_file).unwrap_or_default();
        // Some(None): a daemon from before the version handshake.
        let version = match server::send_request(&Request::Version).await {
            Ok(Response::Version { version }) => Some(Some(version)),
            Ok(Response::Error { message }) if message.starts_with("Invalid request") => Some(None),
            _ => None,
        };
        match &version {
            Some(v) => println!(
                "Daemon is running (pid {}, {}).",
                pid.trim(),
                server::describe_version(v)
            ),
            None => println!("Daemon is running (pid {}).", pid.trim()),
        }
        let current = crate::version_check::current_version();
        if version.is_some_and(|v| v.as_deref() != Some(current)) {
            println!(
                "It is not this tu ({current}): the next command restarts it if it has no \
                 sessions; otherwise `tu daemon stop` does, killing them."
            );
        }

        // Get session count
        if let Ok(Response::SessionList { sessions }) = server::send_request(&Request::List).await {
            println!("Active sessions: {}", sessions.len());
        }
    } else {
        println!("Daemon is not running.");
    }
    Ok(())
}
