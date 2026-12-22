//! Who is asking. Each request is signed for this exact address and body
//! (NIP-98). A signature alone proves only a key, and anyone can make one, so
//! the relay says whether it is a member's: the caller also signs a small
//! read of the relay's (`MEMBER_QUERY`), which this service sends. The relay
//! answers it only for members.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use hyper::{Method, StatusCode};
use nostr::nips::nip98::{HttpMethod, verify_auth_header};
use nostr::{Timestamp, Url};

use crate::api::Refusal;
use crate::config::Config;

/// The signed relay read, `Nostr <base64 event>`, sent when asked for (428).
pub const MEMBER_HEADER: &str = "x-relay-authorization";
/// How long a member stays one here before the relay is asked again.
const MEMBER_FOR: Duration = Duration::from_secs(5 * 60);
const RELAY_TIMEOUT: Duration = Duration::from_secs(10);

/// The body of the relay read the caller signs: its own profile.
pub fn member_query(signer: &str) -> String {
    format!(r#"[{{"kinds":[0],"authors":["{signer}"],"limit":1}}]"#)
}

/// The key that signed this exact request in the last minute.
pub fn signer(url: &str, method: &Method, authorization: &str, body: &[u8]) -> Result<String, Refusal> {
    let url = Url::parse(url).map_err(|_| Refusal::new(StatusCode::BAD_REQUEST, "bad URL"))?;
    let (http_method, body) = match *method {
        Method::GET => (HttpMethod::GET, None),
        Method::POST => (HttpMethod::POST, Some(body)),
        _ => return Err(Refusal::new(StatusCode::METHOD_NOT_ALLOWED, "GET or POST")),
    };
    verify_auth_header(authorization, &url, http_method, Timestamp::now(), body)
        .map(|signer| signer.to_hex())
        .map_err(|error| Refusal::new(StatusCode::UNAUTHORIZED, format!("signature: {error}")))
}

pub struct Members {
    http: reqwest::Client,
    /// Until when each `<origin> <key>` counts as a member.
    known: Mutex<HashMap<String, Instant>>,
}

impl Members {
    pub fn new(config: &Config) -> Result<Self> {
        let mut http = reqwest::Client::builder().timeout(RELAY_TIMEOUT).redirect(reqwest::redirect::Policy::none());
        if let Some(path) = &config.ca {
            let bundle = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            http = http.tls_certs_merge(reqwest::Certificate::from_pem_bundle(&bundle)?);
        }
        Ok(Self { http: http.build()?, known: Mutex::default() })
    }

    /// Refuses `signer` unless `origin`'s relay counts it a member. `token` is
    /// the signed relay read; without one, a key not known yet is asked for it.
    pub async fn check(&self, origin: &str, signer: &str, token: Option<&str>) -> Result<(), Refusal> {
        let key = format!("{origin} {signer}");
        if self.is_known(&key) {
            return Ok(());
        }
        let Some(token) = token else {
            return Err(Refusal::new(StatusCode::PRECONDITION_REQUIRED, "Sign the relay read too"));
        };
        let url = format!("{origin}/query");
        let query = member_query(signer);
        if self::signer(&url, &Method::POST, token, query.as_bytes())? != signer {
            return Err(Refusal::new(StatusCode::UNAUTHORIZED, "The relay read is signed by another key"));
        }
        let answer = self
            .http
            .post(&url)
            .header("authorization", token)
            .header("content-type", "application/json")
            .body(query)
            .send()
            .await
            .map_err(|error| {
                tracing::warn!("asking {origin}: {error:#}");
                Refusal::new(StatusCode::BAD_GATEWAY, "The relay did not answer")
            })?;
        match answer.status().as_u16() {
            200 => {
                self.remember(key);
                Ok(())
            }
            401 | 403 => Err(Refusal::new(StatusCode::FORBIDDEN, "Only members of this community have a board")),
            status => {
                tracing::warn!("asking {origin}: HTTP {status}");
                Err(Refusal::new(StatusCode::BAD_GATEWAY, "The relay did not answer"))
            }
        }
    }

    fn is_known(&self, key: &str) -> bool {
        self.known
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(key)
            .is_some_and(|until| *until > Instant::now())
    }

    pub fn remember(&self, key: String) {
        let now = Instant::now();
        let mut known = self.known.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        known.retain(|_, until| *until > now);
        known.insert(key, now + MEMBER_FOR);
    }
}
