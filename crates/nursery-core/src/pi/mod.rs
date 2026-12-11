//! pi: what nursery knows about `pi --mode rpc` sessions.
//!
//! - [`rpc`]: tolerant pi RPC record types and command builders (the pi
//!   wire protocol; not to be confused with [`crate::engine::protocol`],
//!   the engine's in-process API).
//! - [`sync`]: opening a deck session without lost or duplicated events.
//! - [`reducer`]: the pure transcript reducer, and the transcript's data
//!   model.
//! - [`stats`]: pi's footer status line (tokens, cost, context, model).

pub mod reducer;
pub mod rpc;
pub mod stats;
pub mod sync;
