//! pi-deck: a native client for `pi --mode rpc` sessions under babysit.

// GPUI macros (e.g. `#[gpui_kit::test]`) expand to `gpui::` paths.
extern crate gpui_kit as gpui;

mod deck;
mod definition;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::*;
use pi_deck_core::framing::Framer;
use pi_deck_core::protocol::Line;
use pi_deck_core::reducer::{Transcript, apply};
use pi_deck_core::sync::run_session;
use pi_deck_core::transport::{CliTransport, SessionRef};
use pi_deck_core::ui;

use deck::{DeckView, SessionInfo};
use definition::DefinitionStore;

#[derive(Parser)]
#[command(
    name = "pi-deck",
    version,
    about = "Native client for pi RPC sessions under babysit"
)]
struct Cli {
    /// babysit host of the session: `local`, an SSH destination or `ts://<name>`.
    #[arg(long, default_value = "local")]
    host: String,
    /// babysit session id of a running `pi --mode rpc`.
    #[arg(long)]
    session: Option<String>,
    /// UI definition file (default: ~/.config/pi-deck/ui.json; the built-in
    /// default is used while it does not exist).
    #[arg(long)]
    ui: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Print the JSON Schema of UI definition files.
    Schema,
    /// UI definition tooling.
    Ui {
        #[command(subcommand)]
        command: UiCommand,
    },
}

#[derive(Subcommand)]
enum UiCommand {
    /// Validate a definition file. Exit status 1 when it has errors.
    Check {
        file: PathBuf,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print the built-in default definition.
    Default,
    /// Render a definition against recorded pi RPC records to a PNG.
    Render {
        file: PathBuf,
        /// Raw session output (`babysit log --raw`), JSONL.
        #[arg(long)]
        fixture: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 900.)]
        width: f32,
        #[arg(long, default_value_t = 800.)]
        height: f32,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Some(Command::Schema) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&ui::json_schema()).expect("schema")
            );
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Ui {
            command: UiCommand::Check { file, json },
        }) => ui_check(&file, json),
        Some(Command::Ui {
            command: UiCommand::Default,
        }) => {
            print!("{}", ui::DEFAULT_DEFINITION);
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Ui {
            command:
                UiCommand::Render {
                    file,
                    fixture,
                    out,
                    width,
                    height,
                },
        }) => ui_render(&file, &fixture, &out, width, height).map(|()| ExitCode::SUCCESS),
        None => match cli.session {
            Some(id) => {
                run_window(cli.host, id, cli.ui);
                Ok(ExitCode::SUCCESS)
            }
            None => {
                eprintln!("pi-deck: --session ID is required (see --help)");
                Ok(ExitCode::from(2))
            }
        },
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("pi-deck: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn ui_check(file: &Path, as_json: bool) -> Result<ExitCode> {
    let text =
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let checked = ui::check(&text);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&checked.to_json())?);
    } else {
        for i in &checked.issues {
            let sev = match i.severity {
                ui::Severity::Error => "error",
                ui::Severity::Warning => "warning",
            };
            let pointer = if i.pointer.is_empty() {
                "/"
            } else {
                &i.pointer
            };
            match &i.expected {
                Some(e) => println!("{sev} {pointer}: {} (expected: {e})", i.message),
                None => println!("{sev} {pointer}: {}", i.message),
            }
        }
        if checked.ok() {
            println!("ok");
        }
    }
    Ok(if checked.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn run_window(host: String, id: String, ui_path: Option<PathBuf>) {
    let store = DefinitionStore::load(
        ui_path.unwrap_or_else(definition::default_definition_path),
        true,
    );
    if !store.errors.is_empty() {
        eprintln!(
            "pi-deck: {} has errors; using the built-in default (see {})",
            store.path.display(),
            definition::status_path().display()
        );
    }
    let (cmd_tx, cmd_rx) = mpsc::unbounded();
    let (up_tx, mut up_rx) = mpsc::unbounded();
    let session = SessionRef::new(host.clone(), id.clone());
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.on_window_closed(|cx, _| cx.quit()).detach();
            // The session driver runs on GPUI's background executor; it is
            // runtime-agnostic (async-process / async-io), no tokio.
            let transport = CliTransport::new();
            // Attach processes do not end with the app on their own.
            let on_quit = transport.clone();
            cx.on_app_quit(move |_| {
                on_quit.kill_attached();
                async {}
            })
            .detach();
            cx.background_spawn(async move {
                if let Err(e) = run_session(&transport, session, cmd_rx, up_tx).await {
                    eprintln!("pi-deck: session driver: {e:#}");
                }
            })
            .detach();

            let info = SessionInfo {
                host: host.clone(),
                id: id.clone(),
                status: "connecting".into(),
                offset: 0,
            };
            let first = store.definition.clone();
            let first_errors = store.errors.clone();
            let bounds = Bounds::centered(None, size(px(900.), px(820.)), cx);
            let opening = gpui_kit::open_window(
                WindowOptions {
                    titlebar: Some(TitlebarOptions {
                        title: Some(format!("pi-deck — {id} on {host}").into()),
                        ..Default::default()
                    }),
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| {
                        let mut v =
                            DeckView::new(first, info, Transcript::new(), Some(cmd_tx), window, cx);
                        if !first_errors.is_empty() {
                            v.set_ui_errors(first_errors, cx);
                        }
                        v
                    })
                },
            );
            cx.spawn(async move |cx| {
                let (handle, view) = opening.await?;
                // Session updates: apply everything available as one batch.
                let updates_view = view.clone();
                cx.spawn(async move |cx| {
                    while let Some(u) = up_rx.next().await {
                        let mut batch = vec![u];
                        while let Ok(u) = up_rx.try_recv() {
                            batch.push(u);
                        }
                        updates_view.update(cx, |v, cx| v.apply_updates(batch, cx));
                    }
                })
                .detach();
                // Hot reload of the definition file.
                let mut store = store;
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    if !store.poll() {
                        continue;
                    }
                    let errors = store.errors.clone();
                    let definition = store.definition.clone();
                    let view = view.clone();
                    let result = cx.update_window(handle, move |_, window, cx| {
                        view.update(cx, |v, cx| {
                            if errors.is_empty() {
                                v.set_definition(definition, errors, window, cx)
                            } else {
                                v.set_ui_errors(errors, cx)
                            }
                        })
                    });
                    if result.is_err() {
                        break; // window closed
                    }
                }
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
        });
}

/// Polls a task the executor already ran to completion.
fn ready<T: 'static>(task: Task<T>) -> Result<T> {
    use std::future::Future as _;
    let mut task = std::pin::pin!(task);
    match task
        .as_mut()
        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    {
        std::task::Poll::Ready(v) => Ok(v),
        std::task::Poll::Pending => bail!("window did not open"),
    }
}

fn ui_render(file: &Path, fixture: &Path, out: &Path, width: f32, height: f32) -> Result<()> {
    let text =
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let checked = ui::check(&text);
    let Some(definition) = checked.definition else {
        bail!(
            "{} has errors:\n{}",
            file.display(),
            serde_json::to_string_pretty(&checked.to_json())?
        );
    };
    let bytes = std::fs::read(fixture).with_context(|| format!("reading {}", fixture.display()))?;
    let mut transcript = Transcript::new();
    let mut framer = Framer::new(0);
    for frame in framer.push(&bytes) {
        apply(&mut transcript, &Line::parse(&frame.bytes));
    }
    let info = SessionInfo {
        host: "fixture".into(),
        id: fixture
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        status: "fixture".into(),
        offset: framer.offset(),
    };

    let mut cx = HeadlessAppContext::with_platform(
        gpui_kit::platform::current_platform(true).text_system(),
        Arc::new(gpui_kit::assets::Assets),
        gpui_kit::platform::current_headless_renderer,
    );
    cx.update(gpui_kit::init);
    let opening = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Default::default(),
                    size: size(px(width), px(height)),
                })),
                focus: false,
                show: false,
                ..Default::default()
            },
            cx,
            move |window, cx| {
                cx.new(|cx| DeckView::new(definition, info, transcript, None, window, cx))
            },
        )
    });
    cx.run_until_parked();
    let (handle, _) = ready(opening)??;
    use gpui_kit::test::TestWindowExt as _;
    // A few frames let the list measure its items and settle at the tail.
    for _ in 0..4 {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))?;
        cx.run_until_parked();
    }
    let image = cx
        .capture_screenshot(handle)
        .context("offscreen rendering")?;
    image
        .save(out)
        .with_context(|| format!("writing {}", out.display()))?;
    eprintln!(
        "wrote {} ({}x{} px)",
        out.display(),
        image.width(),
        image.height()
    );
    Ok(())
}
