//! Integration test: a fake pi RPC server under local babysit.
//!
//! Covers opening a session with history (sync from `get_messages`), live
//! streaming, and resuming by offset after the attach connection drops in the
//! middle of a line.
//!
//! Needs `babysit` on PATH (or `NURSERY_BABYSIT`) and `python3`. Without
//! babysit the test is skipped unless `NURSERY_REQUIRE_BABYSIT` is set (CI).

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::channel::mpsc;
use futures::future::{Either, select};
use futures::io::AsyncRead;
use futures::{StreamExt, pin_mut};
use nursery_core::pi::reducer::{ItemBody, Transcript};
use nursery_core::pi::rpc::command;
use nursery_core::pi::sync::{Command, ConnState, Update, run_session};
use nursery_core::screen::Screen;
use nursery_core::transport::{
    Attachment, CliTransport, LogStream, RunSpec, SessionInfo, SessionRef, SessionStatus, Transport,
};

/// Wraps the CLI transport; the first attach (when armed) ends in the middle
/// of the first line containing `needle`, as a dropped connection would.
struct CuttingTransport {
    inner: CliTransport,
    armed: Arc<AtomicBool>,
    needle: &'static [u8],
}

struct CutReader {
    inner: Pin<Box<dyn AsyncRead + Send>>,
    needle: &'static [u8],
    cut: bool,
}

impl AsyncRead for CutReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.cut {
            return Poll::Ready(Ok(0));
        }
        let needle = self.needle;
        match self.inner.as_mut().poll_read(cx, buf) {
            Poll::Ready(Ok(n)) => {
                if let Some(p) = buf[..n].windows(needle.len()).position(|w| w == needle) {
                    self.cut = true;
                    // Deliver a partial line: up to the middle of the needle.
                    return Poll::Ready(Ok(p + needle.len() / 2));
                }
                Poll::Ready(Ok(n))
            }
            other => other,
        }
    }
}

impl Transport for CuttingTransport {
    async fn status(&self, s: &SessionRef) -> Result<SessionStatus> {
        self.inner.status(s).await
    }
    fn attach(&self, s: &SessionRef, since: u64) -> Result<Attachment> {
        let mut a = self.inner.attach(s, since)?;
        if self.armed.swap(false, Ordering::SeqCst) {
            a.reader = Box::pin(CutReader {
                inner: a.reader,
                needle: self.needle,
                cut: false,
            });
        }
        Ok(a)
    }
    fn log(&self, s: &SessionRef, since: u64, follow: bool) -> Result<LogStream> {
        self.inner.log(s, since, follow)
    }
    async fn screenshot(&self, s: &SessionRef) -> Result<Screen> {
        self.inner.screenshot(s).await
    }
    async fn list(&self, host: &str) -> Result<Vec<SessionInfo>> {
        self.inner.list(host).await
    }
    async fn hosts(&self) -> Result<Vec<String>> {
        self.inner.hosts().await
    }
    async fn run(&self, spec: &RunSpec) -> Result<SessionRef> {
        self.inner.run(spec).await
    }
    async fn kill(&self, s: &SessionRef) -> Result<()> {
        self.inner.kill(s).await
    }
}

fn babysit_available() -> bool {
    let program = std::env::var(CliTransport::ENV_OVERRIDE).unwrap_or_else(|_| "babysit".into());
    std::process::Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

struct Run {
    transcript: Transcript,
    updates: Vec<Update>,
}

fn assistant_texts(t: &Transcript) -> Vec<String> {
    t.items
        .iter()
        .filter(|i| matches!(i.body, ItemBody::Assistant { .. }))
        .map(|i| i.to_value()["text"].as_str().unwrap().to_owned())
        .collect()
}

fn user_texts(t: &Transcript) -> Vec<String> {
    t.items
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::User { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// Opens the session, waits for sync, sends `prompt`, and runs until the
/// reply `echo: <prompt>` is complete and the run settled.
async fn open_and_prompt<T: Transport>(transport: &T, session: SessionRef, prompt: &str) -> Run {
    let (cmd_tx, cmd_rx) = mpsc::unbounded();
    let (up_tx, mut up_rx) = mpsc::unbounded();
    // Never fired: the session runs throughout.
    let (_end_tx, end_rx) = futures::channel::oneshot::channel();
    let driver = run_session(transport, session, cmd_rx, end_rx, up_tx);
    let want = format!("echo: {prompt}");
    let collector = async move {
        let mut run = Run {
            transcript: Transcript::new(),
            updates: Vec::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut sent = false;
        // After the run settled the driver asks for the state and the
        // session stats (the status line); the run ends with their answers.
        let mut settled = false;
        let mut refreshed = false;
        loop {
            let next = up_rx.next();
            let timer = async_io::Timer::at(deadline);
            pin_mut!(next, timer);
            let u = match select(next, timer).await {
                Either::Left((Some(u), _)) => u,
                Either::Left((None, _)) => panic!("driver ended early: {:#?}", run.updates),
                Either::Right(_) => panic!("timed out: {:#?}", run.transcript.items),
            };
            u.apply_to(&mut run.transcript);
            let reset = matches!(u, Update::Reset { .. });
            if let Update::Line(nursery_core::pi::rpc::Line::Json(r)) = &u {
                match &r.kind {
                    nursery_core::pi::rpc::Kind::AgentSettled { .. } if sent => settled = true,
                    nursery_core::pi::rpc::Kind::Response(resp)
                        if settled && resp.command.as_deref() == Some("get_session_stats") =>
                    {
                        refreshed = true
                    }
                    _ => {}
                }
            }
            run.updates.push(u);
            if reset && !sent {
                let (cmd, _written) = Command::new(command::prompt(prompt, None));
                cmd_tx.unbounded_send(cmd).unwrap();
                sent = true;
            }
            if sent
                && refreshed
                && !run.transcript.streaming
                && assistant_texts(&run.transcript).last() == Some(&want)
                && run.transcript.items.iter().all(|i| {
                    !matches!(
                        i.body,
                        ItemBody::Assistant {
                            streaming: true,
                            ..
                        }
                    )
                })
            {
                break;
            }
        }
        drop(cmd_tx); // closes the driver
        while let Some(u) = up_rx.next().await {
            u.apply_to(&mut run.transcript);
            run.updates.push(u);
        }
        run
    };
    let (result, run) = futures::join!(driver, collector);
    result.expect("driver");
    run
}

#[test]
fn open_sync_and_resume_by_offset() {
    if !babysit_available() {
        assert!(
            std::env::var_os("NURSERY_REQUIRE_BABYSIT").is_none(),
            "babysit is required but not found"
        );
        eprintln!("skipping: babysit not found");
        return;
    }
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_pi.py");
    let cli = CliTransport::new();
    let session = futures::executor::block_on(cli.run(&RunSpec {
        host: "local".into(),
        namespace: "nursery-test".into(),
        cwd: None,
        command: vec!["python3".into(), "-u".into(), script.into()],
    }))
    .expect("start fake pi");

    let result = std::panic::catch_unwind(|| {
        futures::executor::block_on(async {
            // 1. First client: plain open + prompt.
            let first = open_and_prompt(&cli, session.clone(), "first").await;
            assert_eq!(user_texts(&first.transcript), vec!["first"]);
            assert_eq!(assistant_texts(&first.transcript), vec!["echo: first"]);
            // The stderr line was written before we attached: not shown.
            assert!(
                !first
                    .transcript
                    .items
                    .iter()
                    .any(|i| matches!(i.body, ItemBody::Text { .. }))
            );

            // 2. Second client: history comes from the snapshot, and the
            // first attach drops mid-line during the streamed reply.
            let cutting = CuttingTransport {
                inner: CliTransport::new(),
                armed: Arc::new(AtomicBool::new(true)),
                needle: b"text_delta",
            };
            let second = open_and_prompt(&cutting, session.clone(), "second").await;
            assert!(
                !cutting.armed.load(Ordering::SeqCst),
                "the cutting attach was used"
            );
            let reset = second
                .updates
                .iter()
                .find_map(|u| match u {
                    Update::Reset { messages } => Some(messages.len()),
                    _ => None,
                })
                .expect("synced from get_messages");
            assert_eq!(reset, 2, "snapshot has the first exchange");
            assert!(
                second
                    .updates
                    .iter()
                    .any(|u| matches!(u, Update::State(ConnState::Reconnecting { .. }))),
                "reconnected: {:#?}",
                second.updates
            );
            // Nothing lost or duplicated across the reconnect.
            assert_eq!(user_texts(&second.transcript), vec!["first", "second"]);
            assert_eq!(
                assistant_texts(&second.transcript),
                vec!["echo: first", "echo: second"]
            );
            let raw: Vec<_> = second
                .transcript
                .items
                .iter()
                .filter(|i| matches!(i.body, ItemBody::Raw { .. } | ItemBody::Text { .. }))
                .collect();
            assert!(raw.is_empty(), "no garbled lines: {raw:#?}");
            // The status line from the stats asked for after the run.
            assert_eq!(
                second.transcript.to_value()["stats"]["text"],
                "↑4.0k ↓400 $0.004 2.2%/200k (auto)"
            );

            // The final offset accounts for every byte of the session output.
            let last_offset = second
                .updates
                .iter()
                .rev()
                .find_map(|u| match u {
                    Update::Offset(o) => Some(*o),
                    _ => None,
                })
                .unwrap();
            let status = cli.status(&session).await.unwrap();
            assert_eq!(last_offset, status.output_bytes);
        })
    });
    futures::executor::block_on(cli.kill(&session)).expect("kill fake pi");
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}
