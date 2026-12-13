//! Repository identity.

use serde::{Deserialize, Serialize};
use std::fmt;
use thiserror::Error;

/// A code host Rivet receives events from. Wire value is lowercase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    /// github.com or GitHub Enterprise.
    Github,
}

impl Provider {
    /// The stable wire and storage value.
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Github => "github",
        }
    }

    /// Parses a wire value.
    pub fn parse(s: &str) -> Option<Provider> {
        match s {
            "github" => Some(Provider::Github),
            _ => None,
        }
    }
}

/// Why a repository key was rejected.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RepoKeyError {
    /// The text was not `<provider>:<owner>/<name>`.
    #[error("repository key {0:?} is not of the form <provider>:<owner>/<name>")]
    Malformed(String),
    /// The provider part is unknown.
    #[error("unknown provider {0:?}")]
    UnknownProvider(String),
}

/// A repository on a provider, for example `github:ROMAGroup/Rivet`.
///
/// Owner and name are kept as the provider spells them; comparison is
/// exact. Stored as text, never reused as a numeric key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RepoKey {
    /// Code host.
    pub provider: Provider,
    /// Account or organization that owns the repository.
    pub owner: String,
    /// Repository name.
    pub name: String,
}

fn valid_part(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && s != "."
        && s != ".."
}

impl RepoKey {
    /// Builds a key, rejecting owner or name text a provider would never use.
    pub fn new(provider: Provider, owner: &str, name: &str) -> Result<RepoKey, RepoKeyError> {
        if !valid_part(owner) || !valid_part(name) {
            return Err(RepoKeyError::Malformed(format!("{}/{}", owner, name)));
        }
        Ok(RepoKey { provider, owner: owner.to_string(), name: name.to_string() })
    }

    /// Parses `<provider>:<owner>/<name>`.
    pub fn parse(s: &str) -> Result<RepoKey, RepoKeyError> {
        let (provider, rest) = s.split_once(':').ok_or_else(|| RepoKeyError::Malformed(s.into()))?;
        let provider = Provider::parse(provider).ok_or_else(|| RepoKeyError::UnknownProvider(provider.into()))?;
        let (owner, name) = rest.split_once('/').ok_or_else(|| RepoKeyError::Malformed(s.into()))?;
        RepoKey::new(provider, owner, name).map_err(|_| RepoKeyError::Malformed(s.into()))
    }

    /// `owner/name`, as the provider shows it.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

impl fmt::Display for RepoKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}/{}", self.provider.as_str(), self.owner, self.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_text() {
        let key = RepoKey::new(Provider::Github, "ROMAGroup", "Rivet").unwrap();
        assert_eq!(key.to_string(), "github:ROMAGroup/Rivet");
        assert_eq!(RepoKey::parse("github:ROMAGroup/Rivet").unwrap(), key);
        assert_eq!(key.full_name(), "ROMAGroup/Rivet");
    }

    #[test]
    fn rejects_bad_keys() {
        for bad in ["github:a", "github:/b", "gitlab:a/b", "github:a/b/c", "github:../b", "x", "github:a/ b"] {
            assert!(RepoKey::parse(bad).is_err(), "{bad} should be rejected");
        }
    }
}
