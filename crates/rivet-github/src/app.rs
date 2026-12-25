//! RivetGA GitHub App access: configuration, App JWTs, installation tokens
//! and the few REST calls Rivet makes.
//!
//! Secrets (the private key, the webhook secret, installation tokens) are
//! read from files or the environment, held in memory only, and never
//! printed: their `Debug` output is redacted.

use crate::normalize::{PullRequest, pull_request_state};
use rivet_core::event::ChangeRequestState;
use rivet_core::repo::RepoKey;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Something went wrong talking to GitHub or reading configuration.
#[derive(Debug, thiserror::Error)]
pub enum GithubError {
    /// Configuration is missing or invalid.
    #[error("configuration: {0}")]
    Config(String),
    /// The private key could not be used.
    #[error("private key: {0}")]
    Key(String),
    /// GitHub answered with an error status.
    #[error("GitHub returned {status} for {what}: {message}")]
    Status {
        /// HTTP status.
        status: u16,
        /// Which call.
        what: String,
        /// GitHub's message, shortened.
        message: String,
        /// Seconds GitHub asked us to wait, for rate limits.
        retry_after: Option<u64>,
    },
    /// Network or protocol failure.
    #[error("request to GitHub failed: {0}")]
    Transport(String),
    /// GitHub's answer did not have the expected shape.
    #[error("unexpected response for {what}: {detail}")]
    Decode {
        /// Which call.
        what: String,
        /// What was wrong.
        detail: String,
    },
    /// The name has another repository now than the one that was meant.
    #[error("another repository has the name {0} now")]
    Taken(String),
}

/// Longest wait for one answer.
const LONGEST: Duration = Duration::from_secs(30);
/// Pull requests on a page: so few that it stays under 10 MB, the most that
/// is read, when every description is as long as GitHub lets it be.
const PER_PAGE: usize = 30;

/// Seconds GitHub asks for when it limits without saying how long.
const LEAST_LIMIT_WAIT: u64 = 60;

/// GitHub can't be reached, is failing or is limiting us: the same request
/// may work later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outage {
    /// How many seconds to wait, if known.
    pub seconds: Option<u64>,
    /// What else would have ended like this.
    pub whose: Whose,
}

/// Whose requests an [`Outage`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Whose {
    /// Any request: a limit on this App or address.
    Everyone,
    /// The hourly limit of one installation.
    Installation,
    /// GitHub did not say. It may be down, or fail for one repository.
    Unclear,
}

impl GithubError {
    /// What is wrong with GitHub, or `None` when it is about this request.
    pub fn outage(&self) -> Option<Outage> {
        let unclear = |seconds| Some(Outage { seconds, whose: Whose::Unclear });
        match self {
            GithubError::Transport(_) => unclear(None),
            GithubError::Status { status, retry_after, message, .. } => {
                let message = message.to_ascii_lowercase();
                match status {
                    408 | 500..=599 => unclear(*retry_after),
                    // A 403 is also the answer to a missing permission, which
                    // does not go away by waiting.
                    429 | 403 if *status == 429 || retry_after.is_some() || message.contains("rate limit") => {
                        // Going on after any other limit can get the App
                        // blocked, so what isn't known is for everyone.
                        let one = message.contains("rate limit exceeded for installation");
                        let whose = if one { Whose::Installation } else { Whose::Everyone };
                        Some(Outage { seconds: Some(retry_after.unwrap_or(LEAST_LIMIT_WAIT)), whose })
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

/// Whether an installation can read a repository now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// It can.
    Yes,
    /// Not this one: it is not among those that were selected.
    NotThis,
    /// Nor any other: it is suspended, or was uninstalled.
    None,
}

/// A pull request as GitHub gave it, if it is one of the repository `id`.
fn state_of(repo: &RepoKey, id: Option<u64>, pr: PullRequest) -> Result<ChangeRequestState, GithubError> {
    if id.zip(pr.repository_id()).is_some_and(|(meant, given)| meant != given) {
        return Err(GithubError::Taken(repo.to_string()));
    }
    pull_request_state("pull_request", repo.clone(), pr)
        .map_err(|e| GithubError::Decode { what: "pull request".into(), detail: e.to_string() })
}

/// A secret value whose `Debug` output is redacted.
#[derive(Clone)]
pub struct Secret(Vec<u8>);

impl Secret {
    /// Wraps bytes.
    pub fn new(bytes: Vec<u8>) -> Self {
        Secret(bytes)
    }
    /// The bytes.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(redacted)")
    }
}

/// How Rivet identifies itself as the RivetGA App.
#[derive(Debug, Clone)]
pub struct AppConfig {
    /// JWT issuer: the App's Client ID (preferred by GitHub) or App ID.
    pub issuer: String,
    /// PEM private key.
    pub private_key: Secret,
    /// Webhook secret, if it is set: only `rivet serve` needs it.
    pub webhook_secret: Option<Secret>,
    /// REST API root, `https://api.github.com` unless GitHub Enterprise.
    pub api_base: String,
}

/// Environment variable names, documented in `docs/rivetga-setup.md`.
pub mod env {
    /// The App's Client ID (`Iv23...`).
    pub const CLIENT_ID: &str = "RIVET_GITHUB_CLIENT_ID";
    /// The App's numeric ID, used when no Client ID is set.
    pub const APP_ID: &str = "RIVET_GITHUB_APP_ID";
    /// Path to the App's private key file (`.pem`).
    pub const PRIVATE_KEY_FILE: &str = "RIVET_GITHUB_PRIVATE_KEY_FILE";
    /// Path to a file holding the webhook secret.
    pub const WEBHOOK_SECRET_FILE: &str = "RIVET_GITHUB_WEBHOOK_SECRET_FILE";
    /// The webhook secret itself, when a file is not practical.
    pub const WEBHOOK_SECRET: &str = "RIVET_GITHUB_WEBHOOK_SECRET";
    /// The secret before that, while GitHub is being told the new one.
    pub const WEBHOOK_SECRET_PREVIOUS: &str = "RIVET_GITHUB_WEBHOOK_SECRET_PREVIOUS";
    /// Optional REST API root for GitHub Enterprise Server.
    pub const API_BASE: &str = "RIVET_GITHUB_API_BASE";
}

impl AppConfig {
    /// Reads configuration through `get` (normally `std::env::var`). Files
    /// named by the configuration are read from disk.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<AppConfig, GithubError> {
        let set = |name: &str| get(name).filter(|v| !v.trim().is_empty());
        let issuer = set(env::CLIENT_ID)
            .or_else(|| set(env::APP_ID))
            .ok_or_else(|| GithubError::Config(format!("set {} (or {})", env::CLIENT_ID, env::APP_ID)))?;
        let issuer = issuer.trim().to_string();
        if !issuer.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-') {
            return Err(GithubError::Config("the App ID or Client ID has unexpected characters".into()));
        }
        let key_path =
            get(env::PRIVATE_KEY_FILE).ok_or_else(|| GithubError::Config(format!("set {}", env::PRIVATE_KEY_FILE)))?;
        let private_key = std::fs::read(&key_path)
            .map_err(|e| GithubError::Config(format!("cannot read {}: {e}", env::PRIVATE_KEY_FILE)))?;
        // Not needed here, but one that is set has to be in order.
        let is_set = [env::WEBHOOK_SECRET_FILE, env::WEBHOOK_SECRET].into_iter().any(|name| get(name).is_some());
        let webhook_secret = is_set.then(|| webhook_secret_from_lookup(&get)).transpose()?;
        let api_base = get(env::API_BASE).unwrap_or_else(|| "https://api.github.com".into());
        if !api_base.starts_with("https://") && !is_plain_loopback(&api_base) {
            return Err(GithubError::Config("the API base must use https".into()));
        }
        Ok(AppConfig {
            issuer,
            private_key: Secret(private_key),
            webhook_secret,
            api_base: api_base.trim_end_matches('/').to_string(),
        })
    }

    /// Reads configuration from the process environment.
    pub fn from_env() -> Result<AppConfig, GithubError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }
}

/// True for a plain-HTTP base on 127.0.0.1 itself, with or without a port:
/// the one place a local test server may skip TLS. Anything else that only
/// starts with those characters (another host, user info, another address)
/// is not loopback.
fn is_plain_loopback(base: &str) -> bool {
    let Some(rest) = base.strip_prefix("http://") else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    match authority.strip_prefix("127.0.0.1") {
        Some("") => true,
        Some(port) => port
            .strip_prefix(':')
            .is_some_and(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|c| c.is_ascii_digit())),
        None => false,
    }
}

/// Reads only the webhook secret. The webhook receiver needs nothing
/// else, so it never holds the App's private key.
pub fn webhook_secret_from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Secret, GithubError> {
    let secret = match (get(env::WEBHOOK_SECRET_FILE), get(env::WEBHOOK_SECRET)) {
        (Some(path), _) => std::fs::read(&path)
            .map(|mut b| {
                while b.last().is_some_and(|c| c.is_ascii_whitespace()) {
                    b.pop();
                }
                b
            })
            .map_err(|e| GithubError::Config(format!("cannot read {}: {e}", env::WEBHOOK_SECRET_FILE)))?,
        (None, Some(v)) => v.into_bytes(),
        (None, None) => {
            return Err(GithubError::Config(format!("set {} (or {})", env::WEBHOOK_SECRET_FILE, env::WEBHOOK_SECRET)));
        }
    };
    long_enough(secret, "the webhook secret")
}

/// Reads the previous webhook secret, when there is one.
pub fn previous_webhook_secret_from_lookup(
    get: impl Fn(&str) -> Option<String>,
) -> Result<Option<Secret>, GithubError> {
    let set = get(env::WEBHOOK_SECRET_PREVIOUS).filter(|v| !v.is_empty());
    set.map(|v| long_enough(v.into_bytes(), env::WEBHOOK_SECRET_PREVIOUS)).transpose()
}

fn long_enough(secret: Vec<u8>, what: &str) -> Result<Secret, GithubError> {
    if secret.len() < 16 {
        return Err(GithubError::Config(format!("{what} must be at least 16 characters")));
    }
    Ok(Secret(secret))
}

/// An installation access token.
#[derive(Clone)]
pub struct InstallationToken {
    token: Secret,
    /// When GitHub expires it (Unix seconds).
    pub expires_at: u64,
}

impl InstallationToken {
    /// The token, for an `Authorization` header or Git's extra header.
    pub fn expose(&self) -> &str {
        std::str::from_utf8(self.token.expose()).unwrap_or_default()
    }
}

impl std::fmt::Debug for InstallationToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "InstallationToken(redacted, expires_at: {})", self.expires_at)
    }
}

/// Permissions Rivet asks for on each installation token: the least it
/// needs, scoped to one repository. See `docs/rivetga-setup.md`.
pub const TOKEN_PERMISSIONS: &[(&str, &str)] =
    &[("contents", "read"), ("pull_requests", "read"), ("checks", "write"), ("metadata", "read")];

/// A check run to publish.
#[derive(Debug, Clone, Serialize)]
pub struct CheckRun {
    /// Shown in the checks list.
    pub name: String,
    /// Commit it belongs to.
    pub head_sha: String,
    /// `success`, `neutral`, `failure`...
    pub conclusion: String,
    /// One-line title.
    pub title: String,
    /// Markdown summary (at most 65535 characters).
    pub summary: String,
}

/// RivetGA App client. Caches installation tokens until shortly before
/// they expire.
pub struct AppClient {
    config: AppConfig,
    key: jsonwebtoken::EncodingKey,
    agent: ureq::Agent,
    tokens: Mutex<HashMap<(u64, String), InstallationToken>>,
}

impl std::fmt::Debug for AppClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppClient")
            .field("issuer", &self.config.issuer)
            .field("api_base", &self.config.api_base)
            .finish()
    }
}

#[derive(Serialize)]
struct Claims<'a> {
    iat: u64,
    exp: u64,
    iss: &'a str,
}

#[derive(Deserialize)]
struct TokenResponse {
    token: String,
    expires_at: String,
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    message: String,
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl AppClient {
    /// Builds a client. `use_env_proxy` follows `HTTPS_PROXY`/`NO_PROXY`.
    pub fn new(config: AppConfig, use_env_proxy: bool) -> Result<AppClient, GithubError> {
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(config.private_key.expose())
            .map_err(|e| GithubError::Key(format!("not an RSA private key in PEM format ({e})")))?;
        let builder =
            ureq::Agent::config_builder().timeout_global(Some(LONGEST)).http_status_as_error(false).user_agent("rivet");
        let builder = if use_env_proxy { builder } else { builder.proxy(None) };
        Ok(AppClient { config, key, agent: builder.build().new_agent(), tokens: Mutex::new(HashMap::new()) })
    }

    /// The configuration in use.
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// A short-lived App JWT (backdated 60 s for clock drift, valid 9 min).
    pub fn app_jwt(&self) -> Result<String, GithubError> {
        let now = now_secs();
        let claims = Claims { iat: now.saturating_sub(60), exp: now + 9 * 60, iss: &self.config.issuer };
        jsonwebtoken::encode(&jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256), &claims, &self.key)
            .map_err(|e| GithubError::Key(e.to_string()))
    }

    /// A token for one repository of one installation, with
    /// [`TOKEN_PERMISSIONS`]. Reused until 5 minutes before expiry.
    pub fn installation_token(&self, installation_id: u64, repo: &RepoKey) -> Result<InstallationToken, GithubError> {
        self.token_within(LONGEST, installation_id, repo)
    }

    fn token_within(
        &self,
        most: Duration,
        installation_id: u64,
        repo: &RepoKey,
    ) -> Result<InstallationToken, GithubError> {
        let key = (installation_id, repo.name.clone());
        {
            let cache = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(t) = cache.get(&key).filter(|t| t.expires_at > now_secs() + 300) {
                return Ok(t.clone());
            }
        }
        self.new_token(most, installation_id, repo)
    }

    /// Asks GitHub whether an installation can read a repository now, by the
    /// token that it needs for that anyway. One from before says nothing: the
    /// installation may have been suspended since.
    pub fn access(&self, installation_id: u64, repo: &RepoKey, most: Duration) -> Result<Access, GithubError> {
        match self.new_token(most.min(LONGEST), installation_id, repo) {
            Ok(_) => Ok(Access::Yes),
            Err(e) if e.outage().is_some() => Err(e),
            Err(GithubError::Status { status: 422, .. }) => Ok(Access::NotThis),
            Err(GithubError::Status { status: 403 | 404, .. }) => Ok(Access::None),
            Err(e) => Err(e), // about Rivet, not about the installation
        }
    }

    fn new_token(
        &self,
        most: Duration,
        installation_id: u64,
        repo: &RepoKey,
    ) -> Result<InstallationToken, GithubError> {
        let permissions: serde_json::Map<String, serde_json::Value> =
            TOKEN_PERMISSIONS.iter().map(|(k, v)| (k.to_string(), serde_json::Value::from(*v))).collect();
        let body = serde_json::json!({ "repositories": [repo.name], "permissions": permissions });
        let url = format!("{}/app/installations/{installation_id}/access_tokens", self.config.api_base);
        let jwt = self.app_jwt()?;
        let resp: TokenResponse = self.send(most, "create installation token", "POST", &url, &jwt, Some(&body))?;
        let expires_at = rivet_core::time::parse_rfc3339_ms(&resp.expires_at)
            .and_then(|ms| u64::try_from(ms / 1000).ok())
            .ok_or_else(|| GithubError::Decode {
                what: "installation token".into(),
                detail: "bad expires_at".into(),
            })?;
        let token = InstallationToken { token: Secret(resp.token.into_bytes()), expires_at };
        let key = (installation_id, repo.name.clone());
        self.tokens.lock().unwrap_or_else(|p| p.into_inner()).insert(key, token.clone());
        Ok(token)
    }

    /// Publishes a completed check run on a commit.
    pub fn create_check_run(
        &self,
        token: &InstallationToken,
        repo: &RepoKey,
        run: &CheckRun,
    ) -> Result<u64, GithubError> {
        #[derive(Deserialize)]
        struct Created {
            id: u64,
        }
        let url = format!("{}/repos/{}/{}/check-runs", self.config.api_base, repo.owner, repo.name);
        let body = serde_json::json!({
            "name": run.name,
            "head_sha": run.head_sha,
            "status": "completed",
            "conclusion": run.conclusion,
            "output": { "title": run.title, "summary": run.summary },
        });
        let created: Created = self.send(LONGEST, "create check run", "POST", &url, token.expose(), Some(&body))?;
        Ok(created.id)
    }

    /// Asks GitHub who this App is, which has to do with no repository or
    /// installation. An answer only when GitHub fails even at that.
    pub fn outage(&self) -> Option<Outage> {
        let url = format!("{}/app", self.config.api_base);
        let answer = self
            .app_jwt()
            .and_then(|jwt| self.send::<serde_json::Value>(LONGEST, "read the App", "GET", &url, &jwt, None));
        answer.err().and_then(|e| e.outage())
    }

    /// Every open pull request, for reconciliation after missed webhooks.
    /// `id`, here and below: which repository is meant, by GitHub's own id if
    /// it is known. An answer about another that has its name now is an error
    /// ([`GithubError::Taken`]).
    pub fn open_pull_requests(
        &self,
        token: &InstallationToken,
        repo: &RepoKey,
        id: Option<u64>,
    ) -> Result<Vec<ChangeRequestState>, GithubError> {
        let mut out = Vec::new();
        for page in 1..=5000_usize.div_ceil(PER_PAGE) {
            if self.open_page(LONGEST, token, (repo, id), page, &mut out)? < PER_PAGE {
                return Ok(out);
            }
        }
        Err(GithubError::Decode {
            what: "list pull requests".into(),
            detail: "more than 5000 open pull requests".into(),
        })
    }

    /// The open pull requests that changed last, as many as can be read in
    /// `most`, the wait for an answer that never comes included.
    pub fn latest_pull_requests(
        &self,
        installation_id: u64,
        repo: &RepoKey,
        id: Option<u64>,
        most: Duration,
    ) -> Result<Vec<ChangeRequestState>, GithubError> {
        let end = Instant::now() + most;
        let left = || end.saturating_duration_since(Instant::now());
        let token = self.token_within(most.min(LONGEST), installation_id, repo)?;
        let mut out = Vec::new();
        for page in 1..=5000_usize.div_ceil(PER_PAGE) {
            match self.open_page(left().min(LONGEST), &token, (repo, id), page, &mut out) {
                Ok(PER_PAGE) => {}
                // What came before is the more important part.
                Err(e) if page == 1 || !left().is_zero() => return Err(e),
                _ => break,
            }
        }
        Ok(out)
    }

    /// One pull request as it is now, open or not, asked for at most that
    /// long.
    pub fn pull_request(
        &self,
        installation_id: u64,
        repo: &RepoKey,
        id: Option<u64>,
        number: u64,
        most: Duration,
    ) -> Result<ChangeRequestState, GithubError> {
        let end = Instant::now() + most;
        let token = self.token_within(most.min(LONGEST), installation_id, repo)?;
        let left = end.saturating_duration_since(Instant::now()).min(LONGEST);
        let url = format!("{}/repos/{}/{}/pulls/{number}", self.config.api_base, repo.owner, repo.name);
        let pr: PullRequest = self.send(left, "read pull request", "GET", &url, token.expose(), None)?;
        state_of(repo, id, pr)
    }

    /// Adds one page of the open pull requests, those that changed last
    /// first, and returns how many were on it.
    fn open_page(
        &self,
        most: Duration,
        token: &InstallationToken,
        (repo, id): (&RepoKey, Option<u64>),
        page: usize,
        out: &mut Vec<ChangeRequestState>,
    ) -> Result<usize, GithubError> {
        let url = format!(
            "{}/repos/{}/{}/pulls?state=open&sort=updated&direction=desc&per_page={PER_PAGE}&page={page}",
            self.config.api_base, repo.owner, repo.name
        );
        let prs: Vec<PullRequest> = self.send(most, "list pull requests", "GET", &url, token.expose(), None)?;
        let n = prs.len();
        for pr in prs {
            out.push(state_of(repo, id, pr)?);
        }
        Ok(n)
    }

    fn send<T: for<'de> Deserialize<'de>>(
        &self,
        most: Duration,
        what: &str,
        method: &str,
        url: &str,
        bearer: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<T, GithubError> {
        let auth = format!("Bearer {bearer}");
        let result = match (method, body) {
            ("GET", _) => self
                .agent
                .get(url)
                .config()
                .timeout_global(Some(most))
                .build()
                .header("Authorization", &auth)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .call(),
            (_, body) => self
                .agent
                .post(url)
                .config()
                .timeout_global(Some(most))
                .build()
                .header("Authorization", &auth)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .send_json(body.cloned().unwrap_or(serde_json::Value::Null)),
        };
        let mut resp = result.map_err(|e| GithubError::Transport(e.to_string()))?;
        let status = resp.status().as_u16();
        let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok()).map(String::from);
        let retry_after = header("retry-after").and_then(|v| v.parse().ok()).or_else(|| {
            (header("x-ratelimit-remaining").as_deref() == Some("0"))
                .then(|| header("x-ratelimit-reset").and_then(|r| r.parse::<u64>().ok()))
                .flatten()
                .map(|reset| reset.saturating_sub(now_secs()))
        });
        let text = resp
            .body_mut()
            .with_config()
            .limit(10 * 1024 * 1024)
            .read_to_string()
            .map_err(|e| GithubError::Transport(e.to_string()))?;
        if !(200..300).contains(&status) {
            let message = serde_json::from_str::<ErrorBody>(&text).map(|b| b.message).unwrap_or_default();
            return Err(GithubError::Status {
                status,
                what: what.into(),
                message: message.chars().take(300).collect(),
                retry_after,
            });
        }
        serde_json::from_str(&text).map_err(|e| GithubError::Decode { what: what.into(), detail: e.to_string() })
    }
}

#[cfg(test)]
mod tests {
    use super::{GithubError, is_plain_loopback};

    #[test]
    fn an_outage_or_a_limit_is_told_from_a_bad_request() {
        use super::{Outage, Whose};
        let outage = |status, message: &str, retry_after| {
            GithubError::Status { status, what: "x".into(), message: message.into(), retry_after }.outage()
        };
        let of = |seconds, whose| Some(Outage { seconds, whose });
        let everyone = |s| of(Some(s), Whose::Everyone);
        assert_eq!(outage(403, "API rate limit exceeded", Some(900)), everyone(900));
        assert_eq!(outage(403, "You have exceeded a secondary rate limit", None), everyone(60));
        assert_eq!(outage(403, "x", Some(5)), everyone(5));
        assert_eq!(outage(429, "", None), everyone(60));
        for s in [403, 429] {
            let e = outage(s, "API rate limit exceeded for installation ID 12.", Some(900));
            assert_eq!(e, of(Some(900), Whose::Installation));
        }
        assert_eq!(outage(503, "", Some(7)), of(Some(7), Whose::Unclear));
        for s in [408, 500, 502, 504] {
            assert_eq!(outage(s, "", None), of(None, Whose::Unclear), "{s}");
        }
        assert_eq!(GithubError::Transport("timed out".into()).outage(), of(None, Whose::Unclear));
        for (s, m) in [(403, "Resource not accessible by integration"), (404, "Not Found"), (422, "x"), (401, "x")] {
            assert_eq!(outage(s, m, None), None, "{s}");
        }
        assert_eq!(GithubError::Key("x".into()).outage(), None);
    }

    #[test]
    fn only_127_0_0_1_itself_may_skip_tls() {
        for ok in [
            "http://127.0.0.1",
            "http://127.0.0.1/",
            "http://127.0.0.1:8080/api",
            "http://127.0.0.1?x",
            "http://127.0.0.1#x",
        ] {
            assert!(is_plain_loopback(ok), "{ok}");
        }
        for bad in [
            "http://127.0.0.1:",
            "http://127.0.0.1:123456",
            "http://127.0.0.1:80x",
            "http://127.0.0.1.example",
            "http://127.0.0.1@example.com",
            "http://127.0.0.12",
            "http://localhost:8080",
            "https://127.0.0.1",
            "HTTP://127.0.0.1",
            "",
        ] {
            assert!(!is_plain_loopback(bad), "{bad}");
        }
    }
}
