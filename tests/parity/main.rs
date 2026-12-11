//! Black-box wire parity suite for the theorycraft ledger (crate emcp-ledger).
//!
//! Everything here talks HTTP only: REST under /api/v1, MCP at /mcp, SSE at /api/v1/events. Nothing
//! imports server types, so the same suite is the acceptance gate for the framework-v2 port.
//!
//! Target selection (see `support::Env::start`):
//!   - `PARITY_BASE_URL=http://host:port` drives an already running server (shared, so every test
//!     namespaces its ids and never asserts global counts);
//!   - unset: each test boots today's server in-process on a loopback port with a fresh database
//!     (exact id-allocation assertions are then enabled).
//!
//! The error body shape lives only in `support::error_message` and the `assert_*error*` helpers, so the
//! move from `{"error": msg}` to the framework envelope is a one-place edit.

mod behaviour;
mod mcp;
mod rest;
mod sse;
mod support;
#[path = "../support/backend.rs"]
mod backend;
