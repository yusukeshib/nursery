//! How bytes reach a babysit session. Views and the reducer never see this.
//!
//! [`Transport`] is the interface; [`CliTransport`] runs the `babysit` CLI
//! (macOS). A direct serve-protocol transport (iOS, later) implements the same
//! trait. [`SharedTransport`] is a cheap, cloneable, type-erased handle the
//! app keeps so it does not need to be generic over the transport.

use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use futures::io::{AsyncRead, AsyncWrite};
use serde_json::Value;

use crate::screen::{Screen, parse_screenshot};

/// A session on a host. `host` is `local`, an SSH destination or `ts://name`.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct SessionRef {
    pub host: String,
    pub id: String,
}

impl SessionRef {
    pub fn new(host: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            id: id.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    Running,
    /// Exited, killed or any other non-running state reported by babysit.
    Stopped(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStatus {
    pub state: SessionState,
    pub output_bytes: u64,
    pub exit_code: Option<i64>,
}

impl SessionStatus {
    pub fn is_running(&self) -> bool {
        self.state == SessionState::Running
    }
}

/// A row of `babysit list --json` (or of a `babysit events` snapshot).
///
/// babysit 0.21.0 rows: `id`, `host` (`local` or `ts://<name>`, with
/// `--all-hosts`), `namespace`, `state`, `status`, `alive`, `exit_code`,
/// `started_at`, `last_change`, `cmd`, `note`. `status` accounts for a dead
/// owner (`dead`), while `state` (and `babysit status`) can still say
/// `running` for such a session. There is no working directory; `cwd` is
/// read when a later version adds it. `title` (babysit 0.22.0, `run --title` or `babysit
/// title`) is a human-readable name. The whole row is kept in `raw`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    /// `local` when the row has no host.
    pub host: String,
    pub id: String,
    pub namespace: Option<String>,
    /// `running`, `exited`, `killed`, `dead`, ... (`unknown` when absent):
    /// babysit's `status`, else derived from `state` and `alive`. This is
    /// what nursery trusts for liveness.
    pub state: String,
    pub alive: Option<bool>,
    pub exit_code: Option<i64>,
    /// RFC 3339 timestamp as babysit prints it.
    pub started_at: Option<String>,
    pub cwd: Option<String>,
    /// Human-readable title, when the session has one.
    pub title: Option<String>,
    pub cmd: Vec<String>,
    pub raw: Value,
}

impl SessionInfo {
    /// Reads one list row. Fails only without a string `id`.
    pub fn from_value(raw: Value) -> Result<Self> {
        let s = |k: &str| raw.get(k).and_then(Value::as_str).map(str::to_owned);
        let id = s("id").ok_or_else(|| anyhow!("list row without id: {raw}"))?;
        let alive = raw.get("alive").and_then(Value::as_bool);
        // babysit's `status` already accounts for a dead owner. Older
        // babysit only has `state`, which stays `running` for a session whose
        // owner died (`alive: false`); its CLI shows that as `dead`.
        let state = match s("status").or_else(|| s("state")) {
            Some(st) if (st == "running" || st == "starting") && alive == Some(false) => {
                "dead".to_owned()
            }
            Some(st) => st,
            None => "unknown".to_owned(),
        };
        Ok(Self {
            host: s("host").unwrap_or_else(|| "local".to_owned()),
            id,
            namespace: s("namespace"),
            state,
            alive,
            exit_code: raw.get("exit_code").and_then(Value::as_i64),
            started_at: s("started_at"),
            cwd: s("cwd"),
            title: s("title").filter(|t| !t.trim().is_empty()),
            cmd: raw
                .get("cmd")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            raw,
        })
    }

    pub fn session_ref(&self) -> SessionRef {
        SessionRef::new(self.host.clone(), self.id.clone())
    }

    pub fn is_running(&self) -> bool {
        self.state == "running"
    }

    /// The row as the [`SessionStatus`] of a session that does not run
    /// (`None` while it runs). `output_bytes` is unknown here (0).
    pub fn ended_status(&self) -> Option<SessionStatus> {
        (!self.is_running()).then(|| SessionStatus {
            state: SessionState::Stopped(self.state.clone()),
            output_bytes: 0,
            exit_code: self.exit_code,
        })
    }
}

/// Parses `babysit --host HOST list --json`: every row's `host` is `host`.
pub fn parse_host_list(json: &[u8], host: &str) -> Result<Vec<SessionInfo>> {
    let mut rows = parse_list(json)?;
    for r in &mut rows {
        r.host = host.to_owned();
        r.raw["host"] = Value::String(host.to_owned());
    }
    Ok(rows)
}

/// Parses `babysit list [--all-hosts] --json`. Rows without an id are skipped.
pub fn parse_list(json: &[u8]) -> Result<Vec<SessionInfo>> {
    let v: Value = serde_json::from_slice(json).context("list JSON")?;
    let rows = v
        .as_array()
        .ok_or_else(|| anyhow!("list output is not an array"))?;
    Ok(rows
        .iter()
        .filter_map(|r| SessionInfo::from_value(r.clone()).ok())
        .collect())
}

/// Parses `babysit hosts --json` into `--host` values (`ts://<name>`).
///
/// babysit 0.20.0 prints objects with `host` (`ts://<name>`) and `name`;
/// plain strings are accepted too.
pub fn parse_hosts(json: &[u8]) -> Result<Vec<String>> {
    let v: Value = serde_json::from_slice(json).context("hosts JSON")?;
    let rows = v
        .as_array()
        .ok_or_else(|| anyhow!("hosts output is not an array"))?;
    Ok(rows
        .iter()
        .filter_map(|h| {
            h.as_str()
                .map(str::to_owned)
                .or_else(|| h.get("host").and_then(Value::as_str).map(str::to_owned))
                .or_else(|| {
                    h.get("name")
                        .and_then(Value::as_str)
                        .map(|n| format!("ts://{n}"))
                })
        })
        .collect())
}

/// Babysit's node names: `babysit-<name>` for the host `ts://<name>`.
const NODE_PREFIX: &str = "babysit-";

/// Parses `babysit tailnet status --json` into this machine's `ts://<name>`
/// host. A `host` field (`ts://<name>`) is taken as it is; without one, the
/// name comes from `node` (`babysit-<name>`) as `babysit hosts` derives it.
/// `None` without a node (no serve, or not on the tailnet).
///
/// babysit 0.24.6 prints `{"node": "babysit-<name>", "auth": ..., "ipv4":
/// ..., "listening": ...}`.
pub fn parse_tailnet_self(json: &[u8]) -> Result<Option<String>> {
    let v: Value = serde_json::from_slice(json).context("tailnet status JSON")?;
    let field = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    if let Some(host) = field("host").filter(|h| h.starts_with("ts://") && h.len() > 5) {
        return Ok(Some(host.to_owned()));
    }
    Ok(field("node")
        .and_then(|n| n.strip_prefix(NODE_PREFIX))
        .filter(|n| !n.is_empty())
        .map(|n| format!("ts://{n}")))
}

/// What to start with `run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSpec {
    pub host: String,
    pub namespace: String,
    pub cwd: Option<String>,
    pub command: Vec<String>,
}

pub type BoxReader = Pin<Box<dyn AsyncRead + Send>>;
pub type BoxWriter = Pin<Box<dyn AsyncWrite + Send>>;

/// An open byte pipe to a session: reads its output from the requested
/// offset, writes to its stdin. Dropping it ends the attachment only; the
/// session keeps running.
pub struct Attachment {
    pub reader: BoxReader,
    pub writer: BoxWriter,
    /// Keeps the underlying connection (for the CLI: the attach process)
    /// alive; dropping it closes the connection.
    pub guard: Box<dyn Send>,
}

/// A read-only byte stream of a session's raw output. It has no way to write
/// to the session. Dropping it ends the stream only.
pub struct LogStream {
    pub reader: BoxReader,
    /// Keeps the underlying connection (for the CLI: the log process) alive.
    pub guard: Box<dyn Send>,
}

pub trait Transport: Send + Sync + 'static {
    /// The session's state and output size. babysit 0.21.0 reports
    /// `running` for a session whose owner died; the list row's status
    /// ([`SessionInfo::state`]) says `dead`.
    fn status(&self, session: &SessionRef) -> impl Future<Output = Result<SessionStatus>> + Send;
    /// Streams the session output from byte `since` on, with stdin attached.
    fn attach(&self, session: &SessionRef, since: u64) -> Result<Attachment>;
    /// Streams the session's raw output from byte `since` on. With `follow`
    /// it follows the output until the session exits; without, it ends at
    /// the current end of the output. Read-only by construction: nothing is
    /// ever written to the session.
    fn log(&self, session: &SessionRef, since: u64, follow: bool) -> Result<LogStream>;
    /// The session's current rendered terminal screen.
    fn screenshot(&self, session: &SessionRef) -> impl Future<Output = Result<Screen>> + Send;
    /// `babysit events` of `host`: `hello`, a snapshot of its sessions, then
    /// their changes, as JSON lines (see [`crate::watch`]). A host whose
    /// stream ends before `hello` does not have it (or is down), and its list
    /// is polled with [`Self::list`] while that works.
    fn events(&self, host: &str) -> Result<LogStream> {
        bail!("no session events on {host}")
    }
    /// Every session of `host`, any namespace (rows have `host` set).
    fn list(&self, host: &str) -> impl Future<Output = Result<Vec<SessionInfo>>> + Send;
    /// Remote hosts, as `--host` values (`local` is not included).
    fn hosts(&self) -> impl Future<Output = Result<Vec<String>>> + Send;
    /// This machine as other machines name it, `ts://<name>` (the form
    /// [`Self::hosts`] lists), when its `babysit serve` is on the tailnet.
    /// `None` when it has no tailnet identity (or the transport cannot
    /// tell).
    fn self_host(&self) -> impl Future<Output = Result<Option<String>>> + Send {
        async { Ok(None) }
    }
    fn run(&self, spec: &RunSpec) -> impl Future<Output = Result<SessionRef>> + Send;
    fn kill(&self, session: &SessionRef) -> impl Future<Output = Result<()>> + Send;
    /// Sets the session's title (`babysit title`), or removes it with
    /// `None`. Transports without titles fail, and so does a babysit older
    /// than 0.22.0.
    fn set_title(
        &self,
        session: &SessionRef,
        title: Option<&str>,
    ) -> impl Future<Output = Result<()>> + Send {
        let host = session.host.clone();
        let _ = title;
        async move { bail!("no session titles on {host}") }
    }
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Object-safe form of [`Transport`], implemented for every transport.
trait DynTransport: Send + Sync + 'static {
    fn dyn_status<'a>(&'a self, session: &'a SessionRef) -> BoxFuture<'a, SessionStatus>;
    fn dyn_attach(&self, session: &SessionRef, since: u64) -> Result<Attachment>;
    fn dyn_log(&self, session: &SessionRef, since: u64, follow: bool) -> Result<LogStream>;
    fn dyn_events(&self, host: &str) -> Result<LogStream>;
    fn dyn_screenshot<'a>(&'a self, session: &'a SessionRef) -> BoxFuture<'a, Screen>;
    fn dyn_list<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Vec<SessionInfo>>;
    fn dyn_hosts(&self) -> BoxFuture<'_, Vec<String>>;
    fn dyn_self_host(&self) -> BoxFuture<'_, Option<String>>;
    fn dyn_run<'a>(&'a self, spec: &'a RunSpec) -> BoxFuture<'a, SessionRef>;
    fn dyn_kill<'a>(&'a self, session: &'a SessionRef) -> BoxFuture<'a, ()>;
    fn dyn_set_title<'a>(
        &'a self,
        session: &'a SessionRef,
        title: Option<&'a str>,
    ) -> BoxFuture<'a, ()>;
}

impl<T: Transport> DynTransport for T {
    fn dyn_status<'a>(&'a self, session: &'a SessionRef) -> BoxFuture<'a, SessionStatus> {
        Box::pin(self.status(session))
    }
    fn dyn_attach(&self, session: &SessionRef, since: u64) -> Result<Attachment> {
        self.attach(session, since)
    }
    fn dyn_log(&self, session: &SessionRef, since: u64, follow: bool) -> Result<LogStream> {
        self.log(session, since, follow)
    }
    fn dyn_events(&self, host: &str) -> Result<LogStream> {
        self.events(host)
    }
    fn dyn_screenshot<'a>(&'a self, session: &'a SessionRef) -> BoxFuture<'a, Screen> {
        Box::pin(self.screenshot(session))
    }
    fn dyn_list<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Vec<SessionInfo>> {
        Box::pin(self.list(host))
    }
    fn dyn_hosts(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(self.hosts())
    }
    fn dyn_self_host(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(self.self_host())
    }
    fn dyn_run<'a>(&'a self, spec: &'a RunSpec) -> BoxFuture<'a, SessionRef> {
        Box::pin(self.run(spec))
    }
    fn dyn_kill<'a>(&'a self, session: &'a SessionRef) -> BoxFuture<'a, ()> {
        Box::pin(self.kill(session))
    }
    fn dyn_set_title<'a>(
        &'a self,
        session: &'a SessionRef,
        title: Option<&'a str>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(self.set_title(session, title))
    }
}

/// A cloneable, type-erased [`Transport`].
#[derive(Clone)]
pub struct SharedTransport(Arc<dyn DynTransport>);

impl SharedTransport {
    pub fn new(transport: impl Transport) -> Self {
        Self(Arc::new(transport))
    }
}

impl std::fmt::Debug for SharedTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedTransport")
    }
}

impl Transport for SharedTransport {
    async fn status(&self, session: &SessionRef) -> Result<SessionStatus> {
        self.0.dyn_status(session).await
    }
    fn attach(&self, session: &SessionRef, since: u64) -> Result<Attachment> {
        self.0.dyn_attach(session, since)
    }
    fn log(&self, session: &SessionRef, since: u64, follow: bool) -> Result<LogStream> {
        self.0.dyn_log(session, since, follow)
    }
    fn events(&self, host: &str) -> Result<LogStream> {
        self.0.dyn_events(host)
    }
    async fn screenshot(&self, session: &SessionRef) -> Result<Screen> {
        self.0.dyn_screenshot(session).await
    }
    async fn list(&self, host: &str) -> Result<Vec<SessionInfo>> {
        self.0.dyn_list(host).await
    }
    async fn hosts(&self) -> Result<Vec<String>> {
        self.0.dyn_hosts().await
    }
    async fn self_host(&self) -> Result<Option<String>> {
        self.0.dyn_self_host().await
    }
    async fn run(&self, spec: &RunSpec) -> Result<SessionRef> {
        self.0.dyn_run(spec).await
    }
    async fn kill(&self, session: &SessionRef) -> Result<()> {
        self.0.dyn_kill(session).await
    }
    async fn set_title(&self, session: &SessionRef, title: Option<&str>) -> Result<()> {
        self.0.dyn_set_title(session, title).await
    }
}

/// Runs the `babysit` CLI. The binary comes from `$PATH`, or from
/// `NURSERY_BABYSIT` when set.
///
/// Short calls (`status`, `list`, ...) are killed after [`CALL_TIMEOUT`]:
/// babysit 0.20.0 can intermittently wait forever on its own exited
/// `__tailnet-exec` helper. Clones share the set of live attach and log
/// processes, so [`CliTransport::kill_attached`] can stop them when the app
/// quits.
#[derive(Debug, Clone)]
pub struct CliTransport {
    program: String,
    attached: Arc<Mutex<Vec<Arc<Mutex<async_process::Child>>>>>,
}

/// Upper bound for one short babysit call.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(15);

struct AttachGuard {
    child: Arc<Mutex<async_process::Child>>,
    registry: Arc<Mutex<Vec<Arc<Mutex<async_process::Child>>>>>,
}

impl Drop for AttachGuard {
    fn drop(&mut self) {
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
        }
        if let Ok(mut r) = self.registry.lock() {
            r.retain(|c| !Arc::ptr_eq(c, &self.child));
        }
    }
}

impl Default for CliTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl CliTransport {
    pub const ENV_OVERRIDE: &'static str = "NURSERY_BABYSIT";

    pub fn new() -> Self {
        Self {
            program: std::env::var(Self::ENV_OVERRIDE).unwrap_or_else(|_| "babysit".to_owned()),
            attached: Arc::default(),
        }
    }

    pub fn with_program(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            attached: Arc::default(),
        }
    }

    /// Kills every attach and log process started through this transport (or
    /// a clone). Sessions keep running.
    pub fn kill_attached(&self) {
        let children = self.attached.lock().map(|r| r.clone()).unwrap_or_default();
        for c in children {
            if let Ok(mut c) = c.lock() {
                let _ = c.kill();
            }
        }
    }

    fn command(&self, host: &str) -> async_process::Command {
        let mut c = async_process::Command::new(&self.program);
        c.arg("--host").arg(host).kill_on_drop(true);
        c
    }

    async fn output(&self, mut cmd: async_process::Command) -> Result<Vec<u8>> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = spawn_clean(&mut cmd).with_context(|| format!("spawning {}", self.program))?;
        let run = child.output();
        let timeout = async {
            async_io::Timer::after(CALL_TIMEOUT).await;
        };
        futures::pin_mut!(run, timeout);
        let out = match futures::future::select(run, timeout).await {
            futures::future::Either::Left((out, _)) => {
                out.with_context(|| format!("running {}", self.program))?
            }
            // Dropping the output future kills the child (kill_on_drop).
            futures::future::Either::Right(_) => bail!(
                "{} timed out after {}s",
                self.program,
                CALL_TIMEOUT.as_secs()
            ),
        };
        if !out.status.success() {
            bail!(
                "{} failed ({}): {}",
                self.program,
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(out.stdout)
    }
}

/// Spawns `cmd` with an empty signal mask.
///
/// std's `posix_spawn` path keeps the calling thread's signal mask, and
/// GPUI's background executor threads (GCD workers on macOS) block most
/// signals. A babysit child inheriting that mask can wait forever for its
/// own `__tailnet-exec` helper and ignores SIGTERM, so the mask is cleared
/// for the duration of the spawn.
fn spawn_clean(cmd: &mut async_process::Command) -> std::io::Result<async_process::Child> {
    #[cfg(unix)]
    {
        // SAFETY: sigset_t is plain data initialized by sigemptyset;
        // pthread_sigmask only changes this thread's mask, restored below.
        unsafe {
            let mut empty: libc::sigset_t = std::mem::zeroed();
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            libc::pthread_sigmask(libc::SIG_SETMASK, &empty, &mut old);
            let result = cmd.spawn();
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
            result
        }
    }
    #[cfg(not(unix))]
    {
        cmd.spawn()
    }
}

/// Parses `babysit status --json`.
pub fn parse_status(json: &[u8]) -> Result<SessionStatus> {
    let v: Value = serde_json::from_slice(json).context("status JSON")?;
    let s = v.get("status").unwrap_or(&v);
    let output_bytes = s
        .get("output_bytes")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("status without output_bytes: {v}"))?;
    let state = match s.get("state").and_then(Value::as_str) {
        Some("running") => SessionState::Running,
        Some(other) => SessionState::Stopped(other.to_owned()),
        None => SessionState::Stopped("unknown".to_owned()),
    };
    Ok(SessionStatus {
        state,
        output_bytes,
        exit_code: s.get("exit_code").and_then(Value::as_i64),
    })
}

impl Transport for CliTransport {
    async fn status(&self, session: &SessionRef) -> Result<SessionStatus> {
        let mut c = self.command(&session.host);
        c.args(["status", "-s", &session.id, "--json"]);
        parse_status(&self.output(c).await?)
    }

    fn attach(&self, session: &SessionRef, since: u64) -> Result<Attachment> {
        let mut c = self.command(&session.host);
        c.args(["attach", "-s", &session.id, "--since", &since.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child =
            spawn_clean(&mut c).with_context(|| format!("spawning {} attach", self.program))?;
        let reader = child.stdout.take().expect("piped stdout");
        let writer = child.stdin.take().expect("piped stdin");
        let child = Arc::new(Mutex::new(child));
        if let Ok(mut r) = self.attached.lock() {
            r.push(child.clone());
        }
        Ok(Attachment {
            reader: Box::pin(reader),
            writer: Box::pin(writer),
            guard: Box::new(AttachGuard {
                child,
                registry: self.attached.clone(),
            }),
        })
    }

    fn log(&self, session: &SessionRef, since: u64, follow: bool) -> Result<LogStream> {
        let mut c = self.command(&session.host);
        c.args(["log", "-s", &session.id, "--raw"]);
        if follow {
            c.arg("--follow");
        }
        c.args(["--since", &since.to_string()])
            // No stdin pipe at all: this connection cannot write to the
            // session.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child =
            spawn_clean(&mut c).with_context(|| format!("spawning {} log", self.program))?;
        let reader = child.stdout.take().expect("piped stdout");
        let child = Arc::new(Mutex::new(child));
        if let Ok(mut r) = self.attached.lock() {
            r.push(child.clone());
        }
        Ok(LogStream {
            reader: Box::pin(reader),
            guard: Box::new(AttachGuard {
                child,
                registry: self.attached.clone(),
            }),
        })
    }

    fn events(&self, host: &str) -> Result<LogStream> {
        let mut c = self.command(host);
        // `babysit events` ends when its stdin closes: keep a pipe open
        // (nothing is ever written to it).
        c.args(["events", "--interval", "1s"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child =
            spawn_clean(&mut c).with_context(|| format!("spawning {} events", self.program))?;
        let reader = child.stdout.take().expect("piped stdout");
        let stdin = child.stdin.take().expect("piped stdin");
        let child = Arc::new(Mutex::new(child));
        if let Ok(mut r) = self.attached.lock() {
            r.push(child.clone());
        }
        Ok(LogStream {
            reader: Box::pin(reader),
            guard: Box::new((
                AttachGuard {
                    child,
                    registry: self.attached.clone(),
                },
                stdin,
            )),
        })
    }

    async fn screenshot(&self, session: &SessionRef) -> Result<Screen> {
        let mut c = self.command(&session.host);
        c.args(["screenshot", "-s", &session.id, "--format", "json"]);
        parse_screenshot(&self.output(c).await?)
    }

    async fn list(&self, host: &str) -> Result<Vec<SessionInfo>> {
        let mut c = self.command(host);
        c.args(["list", "--json"]);
        parse_host_list(&self.output(c).await?, host)
    }

    async fn hosts(&self) -> Result<Vec<String>> {
        let mut c = async_process::Command::new(&self.program);
        c.args(["hosts", "--json"]).kill_on_drop(true);
        parse_hosts(&self.output(c).await?)
    }

    async fn self_host(&self) -> Result<Option<String>> {
        let mut c = async_process::Command::new(&self.program);
        c.args(["tailnet", "status", "--json"]).kill_on_drop(true);
        parse_tailnet_self(&self.output(c).await?)
    }

    async fn run(&self, spec: &RunSpec) -> Result<SessionRef> {
        let mut c = self.command(&spec.host);
        c.args([
            "run",
            "-d",
            "--no-tty",
            "--json",
            "--namespace",
            &spec.namespace,
        ]);
        if let Some(cwd) = run_cwd(spec, std::env::var_os("HOME")) {
            c.arg("--cwd").arg(cwd);
        }
        c.arg("--").args(&spec.command);
        let v: Value = serde_json::from_slice(&self.output(c).await?)?;
        let id = v
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("run without id: {v}"))?;
        Ok(SessionRef::new(spec.host.clone(), id))
    }

    async fn kill(&self, session: &SessionRef) -> Result<()> {
        let mut c = self.command(&session.host);
        c.args(["kill", "-s", &session.id]);
        self.output(c).await.map(|_| ())
    }

    async fn set_title(&self, session: &SessionRef, title: Option<&str>) -> Result<()> {
        let mut c = self.command(&session.host);
        c.args(["title", "-s", &session.id]);
        match title {
            Some(t) => c.arg("--").arg(t),
            None => c.arg("--clear"),
        };
        self.output(c).await.map(|_| ())
    }
}

/// The `--cwd` of `babysit run` for `spec`: its own, else the home folder
/// `home` on `local`. Without `--cwd`, babysit starts a local command in
/// the caller's working directory, which is `/` for an app opened from the
/// Finder; other hosts already start in the login home.
fn run_cwd(spec: &RunSpec, home: Option<std::ffi::OsString>) -> Option<std::ffi::OsString> {
    match &spec.cwd {
        Some(cwd) => Some(cwd.into()),
        None if spec.host == "local" => home.filter(|h| !h.is_empty()),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_cwd_defaults_to_home_only_on_local() {
        let spec = |host: &str, cwd: Option<&str>| RunSpec {
            host: host.into(),
            namespace: "pi-rpc".into(),
            cwd: cwd.map(Into::into),
            command: vec!["pi".into()],
        };
        let home = || Some("/Users/me".into());
        assert_eq!(
            run_cwd(&spec("local", None), home()),
            Some("/Users/me".into())
        );
        assert_eq!(
            run_cwd(&spec("local", Some("/srv")), home()),
            Some("/srv".into())
        );
        assert_eq!(run_cwd(&spec("local", None), None), None);
        assert_eq!(run_cwd(&spec("local", None), Some("".into())), None);
        assert_eq!(run_cwd(&spec("ts://h", None), home()), None);
        assert_eq!(
            run_cwd(&spec("ts://h", Some("/srv")), home()),
            Some("/srv".into())
        );
    }

    #[test]
    fn parses_status_json() {
        let s = parse_status(
            br#"{"session":"a","status":{"child_pid":1,"exit_code":null,"output_bytes":538,"screen_seq":3,"state":"running"}}"#,
        )
        .unwrap();
        assert_eq!(s.output_bytes, 538);
        assert!(s.is_running());
        let s = parse_status(
            br#"{"session":"a","status":{"exit_code":129,"output_bytes":7,"state":"killed"}}"#,
        )
        .unwrap();
        assert_eq!(s.state, SessionState::Stopped("killed".into()));
        assert_eq!(s.exit_code, Some(129));
    }

    /// Recorded `babysit list --all-hosts --json --namespace pi-rpc` (0.20.0).
    const LIST_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/babysit-list-all-hosts.json");
    /// Recorded `babysit hosts --json` (0.20.0).
    const HOSTS_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/babysit-hosts.json");

    #[test]
    fn parses_recorded_list_across_hosts() {
        let rows = parse_list(LIST_FIXTURE).unwrap();
        let raw: Vec<Value> = serde_json::from_slice(LIST_FIXTURE).unwrap();
        assert_eq!(rows.len(), raw.len());
        let hosts: std::collections::BTreeSet<&str> =
            rows.iter().map(|r| r.host.as_str()).collect();
        assert!(hosts.len() >= 2, "fixture should span hosts: {hosts:?}");
        assert!(hosts.contains("local"), "{hosts:?}");
        assert!(rows.iter().any(|r| r.is_running()));
        assert!(rows.iter().any(|r| !r.is_running()));
        for (row, raw) in rows.iter().zip(&raw) {
            assert_eq!(row.id, raw["id"].as_str().unwrap());
            assert_eq!(row.namespace.as_deref(), Some("pi-rpc"));
            assert_eq!(row.cmd, ["pi", "--mode", "rpc"]);
            assert!(row.started_at.is_some());
            assert_eq!(&row.raw, raw);
        }
        let stopped = rows.iter().find(|r| r.state == "killed").unwrap();
        assert_eq!(stopped.alive, Some(false));
        assert!(stopped.exit_code.is_some());
    }

    #[test]
    fn sessions_with_a_dead_owner_are_dead() {
        let row = |state: &str, alive: Value| {
            SessionInfo::from_value(serde_json::json!({"id": "x", "state": state, "alive": alive}))
                .unwrap()
        };
        for st in ["running", "starting"] {
            let r = row(st, Value::Bool(false));
            assert_eq!(r.state, "dead");
            assert!(!r.is_running());
        }
        assert_eq!(row("running", Value::Bool(true)).state, "running");
        assert_eq!(row("running", Value::Null).state, "running");
        assert_eq!(row("exited", Value::Bool(false)).state, "exited");
        // babysit's own `status` wins.
        let r = SessionInfo::from_value(
            serde_json::json!({"id": "x", "state": "running", "status": "dead"}),
        )
        .unwrap();
        assert_eq!(r.state, "dead");
    }

    #[test]
    fn host_lists_name_their_host_and_rows_tell_liveness() {
        let rows = parse_host_list(
            br#"[{"id":"a","state":"running","status":"dead","exit_code":null},
                 {"id":"b","state":"running","status":"running"}]"#,
            "ts://h",
        )
        .unwrap();
        assert!(
            rows.iter()
                .all(|r| r.host == "ts://h" && r.raw["host"] == "ts://h")
        );
        // `babysit status` would say running for `a`; its row says dead.
        assert_eq!(
            rows[0].ended_status(),
            Some(SessionStatus {
                state: SessionState::Stopped("dead".into()),
                output_bytes: 0,
                exit_code: None,
            })
        );
        assert_eq!(rows[1].ended_status(), None);
    }

    #[test]
    fn list_rows_without_host_are_local() {
        let rows = parse_list(br#"[{"id":"a","state":"running"},{"host":"ts://h"}]"#).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_ref(), SessionRef::new("local", "a"));
        assert!(rows[0].is_running());
        assert!(parse_list(b"{}").is_err());
    }

    #[test]
    fn parses_recorded_hosts() {
        let hosts = parse_hosts(HOSTS_FIXTURE).unwrap();
        assert!(!hosts.is_empty());
        assert!(hosts.iter().all(|h| h.starts_with("ts://")), "{hosts:?}");
        assert_eq!(
            parse_hosts(br#"["ts://a", {"name": "b"}]"#).unwrap(),
            ["ts://a", "ts://b"]
        );
    }

    #[test]
    fn parses_the_tailnet_self_host() {
        // As babysit 0.24.6 prints it.
        assert_eq!(
            parse_tailnet_self(
                br#"{"node":"babysit-yusukes-m5-macbook-pro","version":"0.24.6","auth":"authorized","ipv4":"100.112.2.21","listening":true}"#
            )
            .unwrap()
            .as_deref(),
            Some("ts://yusukes-m5-macbook-pro")
        );
        // A `host` field is taken as it is.
        assert_eq!(
            parse_tailnet_self(br#"{"node":"babysit-a","host":"ts://b"}"#)
                .unwrap()
                .as_deref(),
            Some("ts://b")
        );
        // No babysit node name: no tailnet host.
        for json in [
            &br#"{}"#[..],
            br#"{"node":""}"#,
            br#"{"node":"babysit-"}"#,
            br#"{"node":"laptop"}"#,
            br#"{"node":null,"host":""}"#,
        ] {
            assert_eq!(parse_tailnet_self(json).unwrap(), None, "{json:?}");
        }
        assert!(parse_tailnet_self(b"not json").is_err());
    }
}
