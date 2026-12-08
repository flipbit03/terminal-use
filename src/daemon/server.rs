use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use regex::Regex;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant};

use crate::daemon::manager::SessionManager;
use crate::daemon::protocol::{is_shutting_down, Request, Response, SHUTTING_DOWN};

/// Returns the socket path for the daemon.
pub fn socket_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        PathBuf::from(dir).join("tu.sock")
    } else {
        let uid = nix::unistd::getuid();
        PathBuf::from(format!("/tmp/tu-{uid}.sock"))
    }
}

/// Returns the PID file path.
pub fn pid_path() -> PathBuf {
    let sock = socket_path();
    sock.with_extension("pid")
}

/// The lock file a running daemon holds (see `tu daemon start`).
pub fn lock_path() -> PathBuf {
    socket_path().with_extension("lock")
}

/// Check if the daemon is already running.
pub fn is_daemon_running() -> bool {
    let pid_file = pid_path();
    if let Ok(contents) = std::fs::read_to_string(&pid_file) {
        if let Ok(pid) = contents.trim().parse::<i32>() {
            return nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
        }
    }
    false
}

/// `(device, inode)` of the socket file at `path`: tells this daemon's own
/// socket apart from one bound there since.
fn socket_id(path: &Path) -> Option<(u64, u64)> {
    std::fs::symlink_metadata(path)
        .ok()
        .map(|m| (m.dev(), m.ino()))
}

/// The pid of the daemon holding the daemon lock (`tu daemon start` writes
/// it into the lock file), or `None` when no process holds the lock.
pub fn lock_holder() -> Option<i32> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = lock_path();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&path)
        .ok()?;
    // Taking the lock means nobody holds it; it's released on drop.
    if nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock).is_ok() {
        return None;
    }
    std::fs::read_to_string(&path).ok()?.trim().parse().ok()
}

/// Whether a daemon accepts connections on the socket now. The test for
/// "a daemon is up": the pid file can be missing (deleted) or stale.
pub fn is_serving() -> bool {
    std::os::unix::net::UnixStream::connect(socket_path()).is_ok()
}

/// Start the daemon as a background process and wait until it serves. The
/// wait covers `tu daemon start` waiting for a dying daemon's lock (3s).
pub fn start_daemon_background() -> Result<()> {
    let exe = std::env::current_exe().context("cannot find own executable")?;
    std::process::Command::new(exe)
        .arg("daemon")
        .arg("start")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("failed to spawn daemon")?;

    for _ in 0..100 {
        if is_serving() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // The spawned daemon's stderr is /dev/null: say why it didn't come up.
    if let Some(pid) = lock_holder() {
        anyhow::bail!(
            "daemon pid {pid} holds {} but does not answer on {}; `tu daemon stop` stops it",
            lock_path().display(),
            socket_path().display()
        );
    }
    anyhow::bail!("daemon did not start in time")
}

/// After a daemon acknowledged a shutdown: poll until its pid is gone (it
/// unlinks its socket before acknowledging, but the process and pid file
/// linger a moment longer), so a follow-up request can never reach it.
/// `false` if it is still alive after 3s (longer than the daemon's 500ms
/// drain on shutdown).
pub async fn wait_for_daemon_exit() -> bool {
    for _ in 0..300 {
        if !is_daemon_running() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

/// The error when the daemon accepts a connection but doesn't answer.
const HUNG: &str = "the daemon accepts connections but does not answer (hung?); \
                    `tu daemon stop` stops it";

/// What a version check against the running daemon found (#24).
#[derive(Debug, PartialEq, Eq)]
pub enum DaemonVersion {
    /// The daemon runs the expected version.
    Current,
    /// It runs a version that is not older than the expected one (or the
    /// expected one is a dev build): it is left alone, never downgraded.
    NotOlder,
    /// It ran an older version (`None`: one from before the version
    /// handshake) with no sessions, so it was stopped; the next request
    /// starts a fresh daemon from the current binary.
    Stopped { was: Option<String> },
    /// It runs an older version but has sessions, so it was left running.
    Stale {
        was: Option<String>,
        sessions: usize,
    },
    /// It was already shutting down (its socket is gone).
    Gone,
}

/// "tu 1.5.1", or a description of a daemon too old to report its version.
pub fn describe_version(version: &Option<String>) -> String {
    match version {
        Some(v) => format!("tu {v}"),
        None => "an older tu".into(),
    }
}

/// Whether a daemon running `was` (`None`: from before the handshake) should
/// make way for `expected`. Only upgrades: with two installs side by side,
/// each restarting the other's daemon would make commands fail at random.
/// A dev build (0.0.0) never restarts a daemon.
pub fn should_upgrade(was: &Option<String>, expected: &str) -> bool {
    if expected == "0.0.0" {
        return false;
    }
    match was {
        Some(v) => crate::version_check::is_newer(v, expected),
        None => true,
    }
}

/// Compare the running daemon's version with `expected` (the binary that will
/// serve from now on) and, when the daemon is older and has no sessions,
/// stop it. A daemon with sessions is never stopped: they would die with it.
pub async fn reconcile_daemon_version(expected: &str) -> Result<DaemonVersion> {
    // A daemon that accepts but never answers would hang every command.
    let version = tokio::time::timeout(Duration::from_secs(5), send_request(&Request::Version))
        .await
        .map_err(|_| anyhow::anyhow!(HUNG))?;
    let was = match version? {
        Response::Version { version } if version == expected => return Ok(DaemonVersion::Current),
        Response::Version { version } => Some(version),
        // Going away: its socket is already unlinked, and a new daemon waits
        // on the daemon lock until it has exited.
        Response::Error { message } if is_shutting_down(&message) => {
            return Ok(DaemonVersion::Gone);
        }
        // A daemon from before the handshake rejects the request type.
        Response::Error { message } if message.starts_with("Invalid request") => None,
        other => anyhow::bail!("unexpected daemon response to Version: {other:?}"),
    };
    if !should_upgrade(&was, expected) {
        return Ok(DaemonVersion::NotOlder);
    }
    let stopped = if was.is_some() {
        // Atomic on the daemon side: no session can be created in between,
        // and only the first of concurrent requests is granted.
        match send_request(&Request::ShutdownIfIdle).await? {
            Response::Ok => true,
            Response::Busy { sessions } => return Ok(DaemonVersion::Stale { was, sessions }),
            Response::Error { message } if is_shutting_down(&message) => {
                return Ok(DaemonVersion::Gone);
            }
            other => anyhow::bail!("unexpected daemon response to ShutdownIfIdle: {other:?}"),
        }
    } else {
        // An old daemon has no ShutdownIfIdle: list, then shut down if idle.
        // A session created in the instant between the two would be lost,
        // a race only these pre-handshake daemons have.
        match send_request(&Request::List).await? {
            Response::SessionList { sessions } if !sessions.is_empty() => {
                return Ok(DaemonVersion::Stale {
                    was,
                    sessions: sessions.len(),
                })
            }
            Response::SessionList { .. } => {
                matches!(send_request(&Request::Shutdown).await?, Response::Ok)
            }
            other => anyhow::bail!("unexpected daemon response to List: {other:?}"),
        }
    };
    if !stopped {
        anyhow::bail!("the {} daemon did not shut down", describe_version(&was));
    }
    // No need to wait for it to exit: it unlinked its socket before
    // acknowledging, and the daemon started next waits on the daemon lock
    // (or, for a daemon from before the lock, on its pid) until it is gone.
    // Waiting on the pid file here could instead wait on a successor that
    // a concurrent client already started.
    Ok(DaemonVersion::Stopped { was })
}

/// Ensure a daemon is up, starting it if needed.
///
/// A daemon left over from an older version (e.g. before `tu self update`) is
/// restarted when it has no sessions; with sessions it keeps serving and a
/// warning goes to stderr, since restarting would kill them.
pub async fn ensure_daemon() -> Result<()> {
    let current = crate::version_check::current_version();
    if is_serving() {
        match reconcile_daemon_version(current).await {
            Ok(DaemonVersion::Current | DaemonVersion::NotOlder) => return Ok(()),
            Ok(DaemonVersion::Stale { was, sessions }) => {
                eprintln!(
                    "tu: warning: the daemon is still running {} (this is tu {current}) and \
                     has {sessions} session(s); `tu daemon stop` restarts it but kills them",
                    describe_version(&was)
                );
                return Ok(());
            }
            Ok(DaemonVersion::Stopped { was }) => {
                eprintln!(
                    "tu: restarting the idle daemon ({} -> tu {current})",
                    describe_version(&was)
                );
            }
            // Gone, or the daemon went away meanwhile (e.g. a concurrent
            // client restarted it): start one below.
            Ok(DaemonVersion::Gone) => {}
            Err(_) if !socket_path().exists() => {}
            Err(e) if e.to_string() == HUNG => return Err(e),
            // Otherwise let the actual request deal with the daemon as it is.
            Err(_) => return Ok(()),
        }
    }
    // Several clients may get here at once: the daemon lock lets one daemon
    // start, and every client waits until it serves.
    start_daemon_background()
}

/// Whether `err` (from [`send_request`]) means no daemon was listening: the
/// request never reached one, so it is safe to retry.
fn is_unreachable(err: &anyhow::Error) -> bool {
    err.chain().any(|e| {
        e.downcast_ref::<std::io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            )
        })
    })
}

/// [`ensure_daemon`], then send `req`. Retried once on a fresh daemon when the
/// request certainly did not run: the daemon went away before it connected
/// (a concurrent client restarted it), or refused it while shutting down.
pub async fn request(req: &Request) -> Result<Response> {
    ensure_daemon().await?;
    match send_request(req).await {
        Err(e) if is_unreachable(&e) => {}
        // The next ensure_daemon starts a fresh daemon, which waits on the
        // daemon lock until this one has exited.
        Ok(Response::Error { message }) if is_shutting_down(&message) => {}
        other => return other,
    }
    ensure_daemon().await?;
    send_request(req).await
}

/// Send a request to the daemon and receive a response.
pub async fn send_request(req: &Request) -> Result<Response> {
    let sock = socket_path();
    let stream = tokio::net::UnixStream::connect(&sock)
        .await
        .context("cannot connect to daemon — is it running?")?;

    let (reader, mut writer) = stream.into_split();

    let mut json = serde_json::to_string(req)?;
    json.push('\n');
    writer
        .write_all(json.as_bytes())
        .await
        .context("write to daemon")?;
    writer.flush().await?;

    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();
    buf_reader
        .read_line(&mut line)
        .await
        .context("read from daemon")?;

    let response: Response = serde_json::from_str(&line).context("parse daemon response")?;
    Ok(response)
}

/// The socket this daemon serves, shared with connection handlers: a granted
/// shutdown unlinks it once, and only while the path still holds this
/// daemon's socket (never one a successor has bound since).
struct OwnSocket {
    path: PathBuf,
    id: std::sync::Mutex<Option<(u64, u64)>>,
    unlinked: AtomicBool,
}

impl OwnSocket {
    fn id(&self) -> Option<(u64, u64)> {
        *self.id.lock().expect("socket id lock")
    }

    fn unlink_once(&self) {
        if !self.unlinked.swap(true, Ordering::SeqCst)
            && self.id().is_some()
            && socket_id(&self.path) == self.id()
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Run the daemon server (foreground — called from `daemon start`, which
/// holds the daemon lock for the life of the process).
pub async fn run_daemon() -> Result<()> {
    let sock = socket_path();
    let pid_file = pid_path();

    // We hold the daemon lock, so no daemon that takes it is serving here: a
    // socket file at the path is stale.
    if sock.exists() {
        let _ = std::fs::remove_file(&sock);
    }

    std::fs::write(&pid_file, std::process::id().to_string())?;

    let mut listener = UnixListener::bind(&sock).context("bind socket")?;
    let own = Arc::new(OwnSocket {
        path: sock.clone(),
        id: std::sync::Mutex::new(socket_id(&sock)),
        unlinked: AtomicBool::new(false),
    });
    let manager = Arc::new(Mutex::new(SessionManager::new()));
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::mpsc::channel::<()>(1);

    let idle_timeout = std::env::var("TU_IDLE_TIMEOUT")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(28800); // 8 hours
    let idle_timeout_dur = Duration::from_secs(idle_timeout);

    // Every connection's handler, so shutdown can let running ones answer.
    let mut handlers = tokio::task::JoinSet::new();
    let spawn_handler = |handlers: &mut tokio::task::JoinSet<()>, stream| {
        let mgr = manager.clone();
        let tx = shutdown_tx.clone();
        let own = own.clone();
        handlers.spawn(async move {
            handle_connection(stream, &mgr, tx, &own).await;
        });
    };
    let my_pid = std::process::id().to_string();

    // Every second: check the socket and pid file (see below); every 10s:
    // the idle timeout.
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut last_idle_check = Instant::now();
    loop {
        let mut rebind = false;
        tokio::select! {
            result = listener.accept() => {
                match result {
                    Ok((stream, _)) => spawn_handler(&mut handlers, stream),
                    Err(e) => {
                        eprintln!("accept error: {e}");
                    }
                }
            }
            Some(_) = handlers.join_next(), if !handlers.is_empty() => {}
            _ = shutdown_rx.recv() => break,
            _ = tick.tick() => {
                if own.unlinked.load(Ordering::SeqCst) {
                    continue; // shutting down: the socket is gone on purpose
                }
                match socket_id(&sock) {
                    // Still ours: restore a deleted pid file (`tu daemon
                    // stop` reads it).
                    id if id == own.id() => {
                        if std::fs::read_to_string(&pid_file).map_or(true, |c| c.trim() != my_pid) {
                            let _ = std::fs::write(&pid_file, &my_pid);
                        }
                    }
                    // Deleted (by hand, a /tmp cleaner, ...): this daemon still
                    // holds the lock, so no other can start. Bind again rather
                    // than keep running unreachable.
                    None => rebind = true,
                    // Another daemon bound the path (one that takes no lock: tu
                    // before 1.6). Nothing can reach this one any more: stop it,
                    // and its sessions, instead of lingering.
                    Some(_) => {
                        manager.lock().await.handle(Request::Shutdown).await;
                        break;
                    }
                }
                if last_idle_check.elapsed() >= Duration::from_secs(10) {
                    last_idle_check = Instant::now();
                    let mut mgr = manager.lock().await;
                    if mgr.session_count() == 0 && mgr.idle_duration() >= idle_timeout_dur {
                        // Refuse new work before releasing the lock, so a Run
                        // can't slip in and die with the daemon.
                        mgr.handle(Request::Shutdown).await;
                        drop(mgr);
                        break;
                    }
                }
            }
        }
        // Re-check: a shutdown granted since the tick took the socket away
        // on purpose.
        if rebind && !own.unlinked.load(Ordering::SeqCst) {
            match UnixListener::bind(&sock) {
                Ok(l) => {
                    listener = l;
                    *own.id.lock().expect("socket id lock") = socket_id(&sock);
                }
                Err(e) => eprintln!("re-bind {}: {e}", sock.display()),
            }
        }
    }

    // Wind down without dropping anyone. The manager refuses everything from
    // now on (idempotent after a granted shutdown; the idle path has no
    // sessions). Take the socket away so no new client connects (only if it
    // is still ours: a successor's is left alone), answer whatever is still
    // queued on the listener with SHUTTING_DOWN, which clients retry on a
    // fresh daemon, and give running requests a moment (500ms) to answer;
    // a `wait` in flight notices the shutdown and answers at once.
    manager.lock().await.handle(Request::Shutdown).await;
    own.unlink_once();
    while let Ok(Ok((stream, _))) =
        tokio::time::timeout(Duration::from_millis(20), listener.accept()).await
    {
        spawn_handler(&mut handlers, stream);
    }
    drop(listener);
    let _ = tokio::time::timeout(Duration::from_millis(500), async {
        while handlers.join_next().await.is_some() {}
    })
    .await;

    // Remove the pid file only if it still holds our pid.
    if std::fs::read_to_string(&pid_file).is_ok_and(|c| c.trim() == my_pid) {
        let _ = std::fs::remove_file(&pid_file);
    }
    Ok(())
}

async fn handle_connection(
    stream: tokio::net::UnixStream,
    manager: &Mutex<SessionManager>,
    shutdown_tx: tokio::sync::mpsc::Sender<()>,
    own: &OwnSocket,
) {
    let (reader, mut writer) = stream.into_split();
    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();

    match buf_reader.read_line(&mut line).await {
        Ok(0) => return,
        Ok(_) => {}
        Err(e) => {
            eprintln!("read error: {e}");
            return;
        }
    }

    let request: Request = match serde_json::from_str(&line) {
        Ok(req) => req,
        Err(e) => {
            let resp = Response::Error {
                message: format!("Invalid request: {e}"),
            };
            let mut json = serde_json::to_string(&resp).unwrap();
            json.push('\n');
            let _ = writer.write_all(json.as_bytes()).await;
            return;
        }
    };

    let shutdown_requested = matches!(request, Request::Shutdown | Request::ShutdownIfIdle);

    // Wait and Mouse run outside the manager lock so they don't block other
    // requests. Wait polls for up to a few seconds; Mouse paces interpolated
    // motion events with sleeps so the synthetic cursor visibly glides in
    // `tu monitor` and the inner app sees real motion rather than a teleport.
    let response = match request {
        Request::Wait {
            name,
            stable_ms,
            text_pattern,
            timeout_ms,
        } => {
            handle_wait(
                manager,
                &own.unlinked,
                &name,
                stable_ms,
                text_pattern,
                timeout_ms,
            )
            .await
        }
        Request::Mouse {
            name,
            action,
            force,
        } => crate::daemon::manager::handle_mouse_glided(manager, name, action, force).await,
        other => {
            let mut mgr = manager.lock().await;
            mgr.handle(other).await
        }
    };

    // ShutdownIfIdle shuts down only when it was granted (Ok, not Busy).
    let is_shutdown = shutdown_requested && matches!(response, Response::Ok);

    // Unlink the socket before acknowledging a shutdown so no new client can
    // connect to (and create sessions on) a dying daemon. The reply still
    // flushes fine over the already-accepted connection.
    if is_shutdown {
        own.unlink_once();
    }

    let mut json = serde_json::to_string(&response).unwrap();
    json.push('\n');
    let _ = writer.write_all(json.as_bytes()).await;
    let _ = writer.flush().await;

    if is_shutdown {
        // Exit via the normal end of run_daemon (accept loop breaks, pid file
        // cleanup runs) instead of std::process::exit(0) here.
        // try_send: concurrent Shutdowns must not block on a full channel
        // nobody reads once the accept loop has exited.
        let _ = shutdown_tx.try_send(());
    }
}

/// Handle the Wait request without holding the SessionManager lock during the
/// polling loop. We briefly lock the manager to look up the session's parser
/// and size, then drop the lock and poll using the `Arc<Mutex<Parser>>` directly.
async fn handle_wait(
    manager: &Mutex<SessionManager>,
    shutting_down: &AtomicBool,
    name: &str,
    stable_ms: Option<u64>,
    text_pattern: Option<String>,
    timeout_ms: u64,
) -> Response {
    // Briefly lock the manager to validate the session and get a reference to its parser.
    let (parser, size) = {
        let mut mgr = manager.lock().await;
        mgr.touch();
        match mgr.get_session_parser(name) {
            Some(refs) => refs,
            None => {
                return Response::Error {
                    message: format!("Session {name:?} not found"),
                }
            }
        }
    };

    let compiled_regex = if let Some(ref pat) = text_pattern {
        match Regex::new(pat) {
            Ok(re) => Some(re),
            Err(e) => {
                return Response::Error {
                    message: format!("Invalid regex {pat:?}: {e}"),
                }
            }
        }
    } else {
        None
    };

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let stable_duration = stable_ms.map(Duration::from_millis);
    let mut last_content: Option<String> = None;
    let mut stable_since: Option<Instant> = None;

    loop {
        // The daemon is going away (its socket is unlinked): answer now
        // instead of polling a killed session until the timeout.
        if shutting_down.load(Ordering::SeqCst) {
            return Response::Error {
                message: SHUTTING_DOWN.into(),
            };
        }
        if Instant::now() >= deadline {
            return Response::Error {
                message: "Wait timed out".into(),
            };
        }

        // Read the screenshot using the session's parser directly (no manager lock needed).
        let content = screenshot_text_from_parser(&parser, &size).await;

        // Check text pattern
        if let Some(ref re) = compiled_regex {
            if re.is_match(&content) {
                return Response::Ok;
            }
        }

        // Check stability
        if let Some(stable_dur) = stable_duration {
            match &last_content {
                Some(prev) if prev == &content => {
                    if let Some(since) = stable_since {
                        if since.elapsed() >= stable_dur {
                            return Response::Ok;
                        }
                    }
                }
                _ => {
                    last_content = Some(content);
                    stable_since = Some(Instant::now());
                }
            }
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Read the screen contents as plain text from a parser, mirroring
/// `Session::screenshot_text()` — uses the shared `Screen::text_rows`
/// builder so wait, screenshots, and mouse target resolution all see the
/// exact same view of the screen.
async fn screenshot_text_from_parser(
    parser: &Mutex<crate::emu::Parser>,
    _size: &crate::daemon::protocol::TermSize,
) -> String {
    let parser = parser.lock().await;
    let mut lines: Vec<String> = parser
        .screen()
        .text_rows()
        .into_iter()
        .map(|l| l.trim_end().to_string())
        .collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}
