//! Black-box wire suite for the theorycraft ledger (crate emcp-ledger): REST under /api/v1, MCP at /mcp, SSE at
//! /api/v1/events. Nothing here imports server types; every test talks HTTP only.
//!
//! Target selection (see `support::Env::start`):
//!   - unset: each test boots the server in-process with a fresh data directory (exact id-allocation assertions are
//!     then enabled);
//!   - `WIRE_BASE_URL=http://host:port` drives an already running throwaway server (shared, so every test namespaces
//!     its ids and never asserts global counts).
//!
//! emcp-testkit needs one process per test: run it with `cargo nextest run --test wire`. The error body shape
//! lives only in `support::error_message` and the `assert_*error*` helpers.

mod behaviour;
mod mcp;
mod rest;
mod sse;
mod support;
#[path = "../support/backend.rs"]
mod backend;
