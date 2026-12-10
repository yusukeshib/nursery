//! How bytes reach a babysit session. Views and the reducer never see this.
//!
//! M1 implements `status` and `attach` for the CLI transport; `list`,
//! `hosts`, `run` and `kill` are part of the trait so later milestones (and a
//! direct serve-protocol transport for iOS) fit without reshaping it.

use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use futures::io::{AsyncRead, AsyncWrite};
use serde::Deserialize;
use serde_json::Value;

/// A session on a host. `host` is `local`, an SSH destination or `ts://name`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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

/// A row of `babysit list --json`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub alive: Option<bool>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub cmd: Vec<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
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

pub trait Transport: Send + Sync + 'static {
    fn status(&self, session: &SessionRef) -> impl Future<Output = Result<SessionStatus>> + Send;
    /// Streams the session output from byte `since` on, with stdin attached.
    fn attach(&self, session: &SessionRef, since: u64) -> Result<Attachment>;
    fn list(
        &self,
        host: &str,
        namespace: &str,
    ) -> impl Future<Output = Result<Vec<SessionInfo>>> + Send;
    fn hosts(&self) -> impl Future<Output = Result<Vec<String>>> + Send;
    fn run(&self, spec: &RunSpec) -> impl Future<Output = Result<SessionRef>> + Send;
    fn kill(&self, session: &SessionRef) -> impl Future<Output = Result<()>> + Send;
}

/// Runs the `babysit` CLI. The binary comes from `$PATH`, or from
/// `PI_DECK_BABYSIT` when set.
///
/// Short calls (`status`, `list`, ...) are killed after [`CALL_TIMEOUT`]:
/// babysit 0.20.0 can intermittently wait forever on its own exited
/// `__tailnet-exec` helper. Clones share the set of live attach processes,
/// so [`CliTransport::kill_attached`] can stop them when the app quits.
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
    pub const ENV_OVERRIDE: &'static str = "PI_DECK_BABYSIT";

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

    /// Kills every attach process started through this transport (or a
    /// clone). Sessions keep running.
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

    async fn list(&self, host: &str, namespace: &str) -> Result<Vec<SessionInfo>> {
        let mut c = self.command(host);
        c.args(["list", "--json", "--namespace", namespace]);
        Ok(serde_json::from_slice(&self.output(c).await?)?)
    }

    async fn hosts(&self) -> Result<Vec<String>> {
        let mut c = async_process::Command::new(&self.program);
        c.args(["hosts", "--json"]);
        let v: Value = serde_json::from_slice(&self.output(c).await?)?;
        Ok(v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| {
                h.as_str()
                    .or_else(|| h.get("name").and_then(Value::as_str))
                    .map(str::to_owned)
            })
            .collect())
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
        if let Some(cwd) = &spec.cwd {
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
