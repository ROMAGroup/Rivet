//! Repository intelligence for Rivet: reads Git, analyses files and builds
//! the Change Graph for a commit.

pub mod diff;
pub mod extract;
pub mod git;
pub mod lang;
pub mod manifest;
pub mod mirror;
