//! pythia: a read-only MCP server over Loki. The binary in `main.rs` only
//! parses configuration and picks a transport; everything testable lives here.

pub mod http;
pub mod loki;
pub mod prom;
pub mod render;
pub mod schema;
pub mod time;
pub mod tools;
