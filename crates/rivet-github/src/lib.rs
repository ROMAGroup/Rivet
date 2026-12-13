//! GitHub adapter. Everything GitHub-specific lives here: webhook headers
//! and signatures, payload shapes, and App authentication. The rest of
//! Rivet sees only `rivet_core` types.

pub mod webhook;

pub use webhook::{WebhookError, WebhookHeaders, verify_signature};
