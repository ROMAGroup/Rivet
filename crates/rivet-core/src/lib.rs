//! Provider-independent data models shared by every Rivet component.
//!
//! Nothing here knows about GitHub, SQLite or Git. Adapters convert their
//! own data into these types at the edge, so analysis code never sees a
//! provider-specific shape.

pub mod repo;

pub use repo::{Provider, RepoKey};
