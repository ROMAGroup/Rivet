//! Provider-independent data models shared by every Rivet component.
//!
//! Nothing here knows about GitHub, SQLite or Git. Adapters convert their
//! own data into these types at the edge, so analysis code never sees a
//! provider-specific shape.

pub mod cache;
pub mod event;
pub mod finding;
pub mod passport;
pub mod repo;
pub mod time;

pub use event::{
    ChangeRequestState, ChangeRequestStatus, CiConclusion, CiResult, CiSource, DomainEvent, FlowMark, FlowStep,
};
pub use finding::{Confidence, Evidence, EvidenceKind};
pub use repo::{Provider, RepoKey};
