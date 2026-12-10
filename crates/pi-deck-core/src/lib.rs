//! pi-deck core: everything below the views, without GPUI.
//!
//! - [`transport`]: how bytes reach babysit sessions (CLI transport).
//! - [`framing`]: strict JSONL framing with offset accounting.
//! - [`protocol`]: tolerant pi RPC record types and command builders.
//! - [`sync`]: opening a session without lost or duplicated events.
//! - [`reducer`]: pure transcript reducer.
//! - [`sessions`]: the session list across hosts and new-session specs.
//! - [`ui`]: UI definition model, validation, bindings, templates, schema.

pub mod framing;
pub mod protocol;
pub mod reducer;
pub mod sessions;
pub mod sync;
pub mod transport;
pub mod ui;
