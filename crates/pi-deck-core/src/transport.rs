//! How bytes reach a babysit session. Views and the reducer never see this.
//!
//! M1 implements `status` and `attach` for the CLI transport; `list`,
//! `hosts`, `run` and `kill` are part of the trait so later milestones (and a
//! direct serve-protocol transport for iOS) fit without reshaping it.

use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;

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
#[derive(Debug, Clone)]
pub struct CliTransport {
    program: String,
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
        }
    }

    pub fn with_program(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
        }
    }

    fn command(&self, host: &str) -> async_process::Command {
        let mut c = async_process::Command::new(&self.program);
        c.arg("--host").arg(host);
        c
    }

    async fn output(&self, mut cmd: async_process::Command) -> Result<Vec<u8>> {
        let out = cmd
            .stdin(Stdio::null())
            .output()
            .await
            .with_context(|| format!("running {}", self.program))?;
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
        let mut child = c
            .spawn()
            .with_context(|| format!("spawning {} attach", self.program))?;
        let reader = child.stdout.take().expect("piped stdout");
        let writer = child.stdin.take().expect("piped stdin");
        Ok(Attachment {
            reader: Box::pin(reader),
            writer: Box::pin(writer),
            guard: Box::new(child),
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
