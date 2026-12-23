//! Repository intelligence for Rivet: reads Git, analyses files and builds
//! the Change Graph for a commit.

pub mod diff;
pub mod disk;
pub mod extract;
pub mod git;
pub mod graph;
pub mod indexer;
pub mod lang;
pub mod manifest;
pub mod mirror;
pub mod process;

pub use graph::{ChangeGraph, Edge, EdgeKind, FileNode, Module, Reach, Unresolved};
pub use indexer::{Comparison, IndexError, IndexOptions, IndexStats, compare, index_commit};
