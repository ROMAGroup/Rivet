//! The `rivet` command's building blocks: the webhook receiver, the event
//! worker and local analysis. `main.rs` only parses arguments.

pub mod flow;
mod holds;
pub mod intake;
pub mod local;
pub mod mcp;
pub mod ready;
pub mod serve;
pub mod worker;
