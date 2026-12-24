//! Webhook delivery checks: headers and the `X-Hub-Signature-256` HMAC.

use crate::app::Secret;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use thiserror::Error;

/// GitHub's maximum webhook payload size. Larger bodies are rejected
/// before they are read in full.
pub const MAX_PAYLOAD_BYTES: usize = 25 * 1024 * 1024;

/// Why a delivery was rejected. Messages are safe to log: they never
/// include the secret or the body.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum WebhookError {
    /// A required header is absent.
    #[error("missing header {0}")]
    MissingHeader(&'static str),
    /// A header has a value GitHub would never send.
    #[error("malformed header {0}")]
    MalformedHeader(&'static str),
    /// The signature does not match the body and the configured secret.
    #[error("signature does not match; check the webhook secret configured on the App")]
    BadSignature,
}

/// The headers Rivet needs from a delivery, validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookHeaders {
    /// `X-GitHub-Event`, for example `pull_request`.
    pub event: String,
    /// `X-GitHub-Delivery`, unique per delivery and repeated on redelivery.
    pub delivery_id: String,
    /// `X-Hub-Signature-256` value.
    pub signature: String,
}

impl WebhookHeaders {
    /// Validates headers looked up by (case-insensitive) name via `get`.
    pub fn parse<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Result<Self, WebhookError> {
        let event = get("X-GitHub-Event").ok_or(WebhookError::MissingHeader("X-GitHub-Event"))?;
        let delivery = get("X-GitHub-Delivery").ok_or(WebhookError::MissingHeader("X-GitHub-Delivery"))?;
        let signature = get("X-Hub-Signature-256").ok_or(WebhookError::MissingHeader("X-Hub-Signature-256"))?;
        if event.is_empty() || event.len() > 64 || !event.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            return Err(WebhookError::MalformedHeader("X-GitHub-Event"));
        }
        if delivery.is_empty()
            || delivery.len() > 64
            || !delivery.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(WebhookError::MalformedHeader("X-GitHub-Delivery"));
        }
        Ok(WebhookHeaders { event: event.into(), delivery_id: delivery.into(), signature: signature.into() })
    }
}

/// Whose a delivery is, read without looking at the rest of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Source {
    /// `owner/name` of the repository, when it is about one.
    pub repo: Option<String>,
    /// The installation it was sent for.
    pub installation: Option<u64>,
}

impl Source {
    /// Reads a stored body. One that can't be read has no source.
    pub fn of(body: &[u8]) -> Source {
        #[derive(serde::Deserialize)]
        struct Named {
            full_name: String,
        }
        #[derive(serde::Deserialize)]
        struct Numbered {
            id: u64,
        }
        #[derive(serde::Deserialize)]
        struct Body {
            repository: Option<Named>,
            installation: Option<Numbered>,
        }
        serde_json::from_slice::<Body>(body).map_or_else(
            |_| Source::default(),
            |b| Source { repo: b.repository.map(|r| r.full_name), installation: b.installation.map(|i| i.id) },
        )
    }
}

/// True when a signature has the form GitHub gives it: `sha256=` and 64 hex
/// digits. Any other can't be right, so its body need not be read.
pub fn signature_is_well_formed(header: &str) -> bool {
    header.strip_prefix("sha256=").is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Checks `X-Hub-Signature-256` against `body` in constant time.
pub fn verify_signature(secret: &[u8], body: &[u8], header: &str) -> Result<(), WebhookError> {
    let hex_sig = header.strip_prefix("sha256=").ok_or(WebhookError::MalformedHeader("X-Hub-Signature-256"))?;
    let expected = hex::decode(hex_sig).map_err(|_| WebhookError::MalformedHeader("X-Hub-Signature-256"))?;
    if secret.is_empty() {
        // An empty secret would accept anyone who knows the scheme.
        return Err(WebhookError::BadSignature);
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).map_err(|_| WebhookError::BadSignature)?;
    mac.update(body);
    mac.verify_slice(&expected).map_err(|_| WebhookError::BadSignature)
}

/// The webhook secret, and the one before it while it is being changed:
/// GitHub and Rivet can't be told the new one at the same moment, and GitHub
/// does not send a delivery again that was refused in between.
#[derive(Debug, Clone)]
pub struct WebhookSecrets {
    /// The one GitHub is to use.
    pub current: Secret,
    /// The one it may still use.
    pub previous: Option<Secret>,
}

impl From<Secret> for WebhookSecrets {
    fn from(current: Secret) -> Self {
        WebhookSecrets { current, previous: None }
    }
}

/// Which secret a delivery was signed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignedWith {
    /// The current one.
    Current,
    /// The previous one.
    Previous,
}

impl WebhookSecrets {
    /// Checks `X-Hub-Signature-256` against `body`. Both secrets are always
    /// tried, so the time taken does not tell which of them it was.
    pub fn verify(&self, body: &[u8], header: &str) -> Result<SignedWith, WebhookError> {
        let current = verify_signature(self.current.expose(), body, header);
        let previous = self.previous.as_ref().map(|s| verify_signature(s.expose(), body, header));
        match (current, previous) {
            (Ok(()), _) => Ok(SignedWith::Current),
            (_, Some(Ok(()))) => Ok(SignedWith::Previous),
            (Err(e), _) => Err(e),
        }
    }
}

/// Computes the header value for `body`. Used by tests and local tools.
pub fn sign(secret: &[u8], body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC accepts keys of any length");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_is_read_from_any_event() {
        let of = |body: &str| Source::of(body.as_bytes());
        let both =
            of(r#"{"action":"x","installation":{"id":7,"node_id":"n"},"repository":{"id":1,"full_name":"a/b"}}"#);
        assert_eq!(both, Source { repo: Some("a/b".into()), installation: Some(7) });
        assert_eq!(of(r#"{"installation":{"id":7},"repositories":[]}"#), Source { repo: None, installation: Some(7) });
        for odd in ["", "{", "[]", "{}", r#"{"repository":null}"#, r#"{"repository":3}"#] {
            assert_eq!(of(odd), Source::default(), "{odd}");
        }
    }

    #[test]
    fn the_previous_secret_is_good_only_while_it_is_set() {
        let secret = |s: &str| Secret::new(s.as_bytes().to_vec());
        let both = WebhookSecrets { current: secret("the-new-secret-1"), previous: Some(secret("the-old-secret-1")) };
        let new = sign(b"the-new-secret-1", b"body");
        let old = sign(b"the-old-secret-1", b"body");
        assert_eq!(both.verify(b"body", &new), Ok(SignedWith::Current));
        assert_eq!(both.verify(b"body", &old), Ok(SignedWith::Previous));
        for bad in [sign(b"another-secret-1", b"body"), sign(b"the-old-secret-1", b"other"), String::new()] {
            assert!(both.verify(b"body", &bad).is_err(), "{bad}");
        }
        let one = WebhookSecrets::from(secret("the-new-secret-1"));
        assert_eq!(one.verify(b"body", &old), Err(WebhookError::BadSignature));
        assert!(!format!("{both:?}").contains("secret-1"));
        // An empty one would let in anyone who knows the scheme.
        let empty = WebhookSecrets { previous: Some(Secret::new(vec![])), ..both };
        assert!(empty.verify(b"body", &sign(b"", b"body")).is_err());
    }

    #[test]
    fn github_documented_example() {
        // From GitHub's "Validating webhook deliveries" docs.
        let header = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        assert_eq!(verify_signature(b"It's a Secret to Everybody", b"Hello, World!", header), Ok(()));
        assert_eq!(sign(b"It's a Secret to Everybody", b"Hello, World!"), header);
    }

    #[test]
    fn rejects_tampering_and_bad_formats() {
        let good = sign(b"s3cret", b"{}");
        assert_eq!(verify_signature(b"s3cret", b"{} ", &good), Err(WebhookError::BadSignature));
        assert_eq!(verify_signature(b"other", b"{}", &good), Err(WebhookError::BadSignature));
        assert_eq!(verify_signature(b"", b"{}", &sign(b"", b"{}")), Err(WebhookError::BadSignature));
        let sha1 = good.replace("sha256=", "sha1=");
        assert_eq!(
            verify_signature(b"s3cret", b"{}", &sha1),
            Err(WebhookError::MalformedHeader("X-Hub-Signature-256"))
        );
        assert_eq!(
            verify_signature(b"s3cret", b"{}", "sha256=zz"),
            Err(WebhookError::MalformedHeader("X-Hub-Signature-256"))
        );
        let truncated = &good[..good.len() - 2];
        assert_eq!(verify_signature(b"s3cret", b"{}", truncated), Err(WebhookError::BadSignature));
    }

    #[test]
    fn signatures_that_cannot_be_right_are_told_by_their_form() {
        let good = sign(b"s3cret", b"{}");
        assert!(
            signature_is_well_formed(&good) && signature_is_well_formed(&good.to_uppercase().replace("SHA", "sha"))
        );
        let non_hex = good.replace(char::is_numeric, "g");
        for bad in ["", "sha256=", "sha256=00", &good[..70], &format!("{good}0"), &good[7..], &non_hex] {
            assert!(!signature_is_well_formed(bad), "{bad:?}");
            assert!(verify_signature(b"s3cret", b"{}", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn header_validation() {
        let headers = |e: &'static str, d: &'static str| {
            move |name: &str| match name {
                "X-GitHub-Event" => Some(e),
                "X-GitHub-Delivery" => Some(d),
                "X-Hub-Signature-256" => Some("sha256=00"),
                _ => None,
            }
        };
        let ok = WebhookHeaders::parse(headers("pull_request", "72d3162e-cc78-11e3-81ab-4c9367dc0958")).unwrap();
        assert_eq!(ok.event, "pull_request");
        assert!(WebhookHeaders::parse(headers("Pull Request", "x")).is_err());
        assert!(WebhookHeaders::parse(headers("push", "../../etc")).is_err());
        assert!(WebhookHeaders::parse(headers("push", "")).is_err());
        assert_eq!(WebhookHeaders::parse(|_| None), Err(WebhookError::MissingHeader("X-GitHub-Event")));
    }
}
