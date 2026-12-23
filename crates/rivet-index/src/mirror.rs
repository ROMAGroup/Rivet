//! Local bare mirrors of remote repositories, fetched with a short-lived
//! credential that never touches disk or the command line.

use crate::git::{GitError, GitRepo, Result, stream};
use rivet_core::event::is_object_id;
use std::path::Path;

/// An HTTP header Git sends on fetch (for example an installation token
/// as basic auth). Passed through Git's environment-based configuration,
/// so it never appears in `ps` output or in the mirror's config file.
pub struct FetchAuth {
    /// URL prefix the header applies to, e.g. `https://github.com/`.
    pub url_prefix: String,
    /// Full header line, e.g. `AUTHORIZATION: basic ...`.
    pub header: String,
}

impl std::fmt::Debug for FetchAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FetchAuth({}, redacted)", self.url_prefix)
    }
}

/// Where fetched commits are recorded in a mirror, one ref per commit.
const FETCHED_REFS: &str = "refs/rivet/fetched/";

impl GitRepo {
    /// Opens the bare repository at `dir`, creating it when missing.
    pub fn open_or_init_bare(dir: &Path) -> Result<GitRepo> {
        if !dir.join("HEAD").exists() {
            std::fs::create_dir_all(dir)?;
            let repo = GitRepo::new(dir);
            repo.run(&["init", "-q", "--bare"])?;
            // Mirrors are machine-managed: no hooks, no automatic gc pauses.
            repo.run(&["config", "gc.auto", "0"])?;
            return Ok(repo);
        }
        Ok(GitRepo::new(dir))
    }

    /// Fetches the given commits from `url` unless they are present.
    /// Returns how many were fetched.
    pub fn fetch_commits(&self, url: &str, commits: &[&str], auth: Option<&FetchAuth>) -> Result<usize> {
        if !(url.starts_with("https://") || url.starts_with("file://") || Path::new(url).is_absolute()) {
            return Err(GitError::BadRevision(url.to_string()));
        }
        let missing: Vec<&str> = commits.iter().copied().filter(|c| !self.has_commit(c)).collect();
        if missing.is_empty() {
            return Ok(0);
        }
        if let Some(bad) = missing.iter().find(|c| !is_object_id(c)) {
            return Err(GitError::BadRevision(bad.to_string()));
        }
        let stalled = format!("http.lowSpeedTime={}", self.limits().stalled.as_secs().max(1));
        let mut cmd = self.command();
        cmd.args([
            "-c",
            "protocol.version=2",
            // Git would send the token on to wherever a redirect leads.
            "-c",
            "http.followRedirects=false",
            // Always one pack: unpacked, each object would be a file of its
            // own, and the limit on file size would hold for none of them.
            "-c",
            "fetch.unpackLimit=1",
            // Nothing that goes on after the fetch.
            "-c",
            "maintenance.auto=false",
            // A server that stops sending is given up on.
            "-c",
            "http.lowSpeedLimit=1000",
            "-c",
            &stalled,
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--end-of-options",
            url,
        ]);
        // Fetch each commit into a ref of its own. The refs are what Git
        // offers the server as commits it already has, so the next fetch
        // transfers only new objects instead of the whole history again;
        // they also keep the commits reachable.
        cmd.args(missing.iter().map(|c| format!("{c}:{FETCHED_REFS}{c}")));
        if let Some(a) = auth {
            cmd.envs(auth_env(a));
        }
        stream(cmd, "fetch", self.limits(), |out| Ok(std::io::copy(out, &mut std::io::sink())?))?;
        Ok(missing.len())
    }

    /// The best common ancestor, or `None` for unrelated histories. A
    /// commit that isn't in the repository is an error, not "unrelated".
    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>> {
        let a = self.resolve_commit(a)?;
        let b = self.resolve_commit(b)?;
        let (a, b) = (a.as_str(), b.as_str());
        match self.run(&["merge-base", "--end-of-options", a, b]) {
            Ok(out) => Ok(Some(String::from_utf8_lossy(&out).trim().to_string()).filter(|o| is_object_id(o))),
            Err(GitError::Failed { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Environment that makes Git send the auth header on fetches under the
/// URL prefix only, without writing it to any config file.
fn auth_env(a: &FetchAuth) -> [(&'static str, String); 3] {
    [
        ("GIT_CONFIG_COUNT", "1".to_string()),
        ("GIT_CONFIG_KEY_0", format!("http.{}.extraheader", a.url_prefix)),
        ("GIT_CONFIG_VALUE_0", a.header.clone()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testrepo::TestRepo;

    #[test]
    fn mirror_fetches_only_missing_commits() {
        let src = TestRepo::new("mirror-src");
        let base = src.commit(&[("a.txt", "1")], "one");
        src.git(&["checkout", "-q", "-b", "topic"]);
        let head = src.commit(&[("a.txt", "2")], "two");
        let dir = std::env::temp_dir().join(format!("rivet-mirror-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mirror = GitRepo::open_or_init_bare(&dir).unwrap();
        let url = src.path().display().to_string();
        assert_eq!(mirror.fetch_commits(&url, &[&base, &head], None).unwrap(), 2);
        assert_eq!(mirror.fetch_commits(&url, &[&base, &head], None).unwrap(), 0);
        assert_eq!(mirror.merge_base(&base, &head).unwrap().as_deref(), Some(base.as_str()));
        assert!(mirror.fetch_commits("http://insecure.example/x", &[&base], None).is_err());
        assert!(mirror.fetch_commits(&url, &["-upload-pack=x"], None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_header_is_scoped_to_its_url_prefix() {
        let a = FetchAuth { url_prefix: "https://github.com/".into(), header: "AUTHORIZATION: basic abc".into() };
        let env = auth_env(&a);
        assert_eq!(env[0], ("GIT_CONFIG_COUNT", "1".to_string()));
        assert_eq!(env[1], ("GIT_CONFIG_KEY_0", "http.https://github.com/.extraheader".to_string()));
        assert_eq!(env[2], ("GIT_CONFIG_VALUE_0", "AUTHORIZATION: basic abc".to_string()));
    }
}
