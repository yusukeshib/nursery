//! nursery core: everything below the views, without GPUI.
//!
//! - [`transport`]: how bytes reach babysit sessions (CLI transport).
//! - [`framing`]: strict JSONL framing with offset accounting.
//! - [`protocol`]: tolerant pi RPC record types and command builders.
//! - [`sync`]: opening a session without lost or duplicated events.
//! - [`reducer`]: pure transcript reducer.
//! - [`tail`]: read-only views of sessions nursery does not control.
//! - [`screen`]: a session's rendered terminal screen.
//! - [`sessions`]: the session list across hosts, session kinds and
//!   new-session specs.
//! - [`filter`]: session list filters and the persisted deck state.
//! - [`tags`]: Finder-style color tags of sessions.
//! - [`stats`]: pi's footer status line (tokens, cost, context, model).
//! - [`engine`]: all state and behavior below the views, and its control
//!   protocol.
//! - [`ui`]: UI definition model, validation, bindings, templates, schema.

pub mod ansi;
pub mod engine;
pub mod filter;
pub mod framing;
pub mod link;
pub mod protocol;
pub mod reducer;
pub mod screen;
pub mod sessions;
pub mod stats;
pub mod sync;
pub mod tags;
pub mod tail;
pub mod transport;
pub mod ui;
pub mod watch;
