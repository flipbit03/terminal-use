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
    // Held by a daemon that is starting up (socket not bound yet), tearing
    // down (socket already unlinked), or re-binding a deleted socket (it
    // checks every second): wait for any of those.
    for _ in 0..300 {
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => return Ok(Some(lock)),
            Err((f, _)) => file = f,
        }
        if server::is_serving() {
            return Ok(None);
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    match server::lock_holder() {
        Some(pid) => anyhow::bail!(
            "daemon pid {pid} holds {} but does not serve; `tu daemon stop` stops it",
            path.display()
        ),
        None => anyhow::bail!("another daemon holds {} and is not serving", path.display()),
    }
}

pub async fn start() -> Result<()> {
    let Some(lock) = lock_daemon().await? else {
        println!("Daemon is already running.");
        return Ok(());
    };
    // Record the holder, so `stop`/`status` can find this daemon even when
    // its socket or pid file is gone.
    {
        use std::io::Write;
        let mut file: &std::fs::File = &lock;
        file.set_len(0)?;
        write!(file, "{}", std::process::id())?;
    }
    // A daemon may serve here without holding this lock: one from before
    // the lock, or one whose lock file was deleted and re-created. Never take
    // a socket that answers away from it.
    if server::is_serving() {
        println!("Daemon is already running.");
        return Ok(());
    }
    if server::is_daemon_running() {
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
    let holder = server::lock_holder();
    if !server::is_daemon_running() && holder.is_none() {
        println!("Daemon is not running.");
        return Ok(());
    }

    if server::socket_path().exists() {
        // The daemon being stopped, to wait for exactly that process: by the
        // time it exits, a concurrent client may have started a successor
        // and rewritten the pid file.
        let target = holder.or_else(|| {
            std::fs::read_to_string(server::pid_path())
                .ok()?
                .trim()
                .parse()
                .ok()
        });
        match server::send_request(&Request::Shutdown).await {
            Ok(Response::Error { message }) => anyhow::bail!("{message}"),
            // Acknowledged: wait until it is gone, so chains like
            // `tu daemon stop && tu run ...` can never reach the dying daemon.
            Ok(_) => {
                let gone = match target {
                    Some(pid) => wait_for_pid_exit(pid).await,
                    None => server::wait_for_daemon_exit().await,
                };
                if gone {
                    println!("Daemon stopped.");
                    return Ok(());
                }
                anyhow::bail!("daemon acknowledged shutdown but did not exit within 3s")
            }
            // Couldn't talk to it: stop the lock holder below, if any.
            Err(_) => {}
        }
    }

    // No socket to ask (deleted, say) but the daemon holding the lock is
    // alive: it can't be asked, so signal it. Only the lock holder is
    // signalled: a pid file can name a pid since reused by another process.
    if let Some(pid) = holder.filter(|&pid| is_tu_daemon(pid)) {
        let pid = nix::unistd::Pid::from_raw(pid);
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM)
            .with_context(|| format!("stop daemon pid {pid}"))?;
        for _ in 0..200 {
            if nix::sys::signal::kill(pid, None).is_err() {
                println!("Daemon stopped.");
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        anyhow::bail!("daemon pid {pid} did not exit within 2s of SIGTERM");
    }

    // A pid file but no lock holder and no socket: a daemon from before the
    // lock that already tore down, or a stale pid file (the pid since reused
    // by an unrelated process). Clean up.
    let _ = std::fs::remove_file(server::pid_path());
    println!("Daemon stopped.");
    Ok(())
}

/// Wait up to 3s for `pid` to exit.
async fn wait_for_pid_exit(pid: i32) -> bool {
    let pid = nix::unistd::Pid::from_raw(pid);
    for _ in 0..300 {
        if nix::sys::signal::kill(pid, None).is_err() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    false
}

/// Whether `pid` runs `tu daemon start` (Linux: from /proc; elsewhere
/// assumed). Guards the SIGTERM in `stop` against a lock file read in the
/// instant a starter held the lock without having written its pid yet.
fn is_tu_daemon(pid: i32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            return false;
        };
        let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
        args.windows(2)
            .any(|w| w == [&b"daemon"[..], &b"start"[..]])
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        true
    }
}

pub async fn status() -> Result<()> {
    let holder = server::lock_holder();
    if !server::socket_path().exists() {
        if let Some(pid) = holder {
            println!(
                "Daemon pid {pid} is running but unreachable (its socket is gone; it re-binds \
                 within a second unless hung). `tu daemon stop` stops it."
            );
            return Ok(());
        }
    }
    if server::is_daemon_running() || holder.is_some() {
        let pid = std::fs::read_to_string(server::pid_path())
            .ok()
            .or(holder.map(|p| p.to_string()))
            .unwrap_or_default();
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
        if let Some(v) = version.filter(|v| v.as_deref() != Some(current)) {
            if server::should_upgrade(&v, current) {
                println!(
                    "It is older than this tu ({current}): the next command restarts it if it \
                     has no sessions; otherwise `tu daemon stop` does, killing them."
                );
            } else {
                println!("It is not this tu ({current}), which leaves it running.");
            }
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
