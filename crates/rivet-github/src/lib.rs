//! GitHub adapter. Everything GitHub-specific lives here: webhook headers
//! and signatures, payload shapes, and App authentication. The rest of
//! Rivet sees only `rivet_core` types.

pub mod app;
pub mod normalize;
pub mod webhook;

pub use app::{AppClient, AppConfig, CheckRun, GithubError, InstallationToken};
pub use normalize::{NamedRepository, named_repositories, normalize};
pub use webhook::{WebhookError, WebhookHeaders, verify_signature};
