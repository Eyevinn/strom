//! Time-limited TURN credentials: the TURN REST API scheme
//! (draft-uberti-behave-turn-rest-00), coturn's `use-auth-secret`.
//!
//! Strom shares only a secret with the TURN server. A TURN URL configured
//! without a user and password gets
//! `username = <expiry-unix-seconds>:<id>` and
//! `password = base64(HMAC-SHA1(secret, username))`. Neither the secret nor a
//! minted password may be logged.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use hmac::{Hmac, Mac};
use sha1::Sha1;
use strom_types::whep::IceServer;

/// Lifetime of a credential handed out by `GET /api/ice-servers`.
pub const DEFAULT_CLIENT_TTL_SECS: u64 = 60 * 60;

/// Lifetime of a credential for Strom's own pipelines. webrtcbin cannot swap
/// credentials on a live session, so this has to outlast a production.
pub const DEFAULT_SERVER_TTL_SECS: u64 = 30 * 24 * 60 * 60;

/// The shared secret and the two credential lifetimes.
#[derive(Clone)]
pub struct TurnAuth {
    secret: String,
    client_ttl_secs: u64,
    server_ttl_secs: u64,
}

impl std::fmt::Debug for TurnAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnAuth")
            .field("secret", &crate::redact::MASK)
            .field("client_ttl_secs", &self.client_ttl_secs)
            .field("server_ttl_secs", &self.server_ttl_secs)
            .finish()
    }
}

impl TurnAuth {
    /// `secrets` may hold several, separated by whitespace, so that the TURN
    /// server can accept an old and a new one during rotation. Strom mints with
    /// the first. `None` when there is no secret: nothing is minted then.
    pub fn from_settings(
        secrets: Option<&str>,
        client_ttl_secs: u64,
        server_ttl_secs: u64,
    ) -> Option<Self> {
        let secret = secrets?.split_whitespace().next()?;
        Some(Self {
            secret: secret.to_string(),
            client_ttl_secs,
            server_ttl_secs,
        })
    }

    /// `url` with a fresh client credential, or `None` if `url` is not a TURN
    /// URL without a user and password.
    pub fn client_ice_server(&self, url: &str, now: SystemTime) -> Option<IceServer> {
        let (scheme, host) = mintable(url)?;
        let (username, password) = self.mint(now, self.client_ttl_secs);
        Some(IceServer {
            urls: format!("{scheme}{host}"),
            username: Some(username),
            credential: Some(password),
        })
    }

    /// The ICE server list for Strom's own pipelines: every TURN URL without a
    /// user and password gets a credential with the server lifetime, and the
    /// other entries are unchanged.
    ///
    /// The minted parts are percent-encoded: webrtcbin splits the userinfo at
    /// the first `:`, which the username holds, and base64 may hold a `/`.
    pub fn pipeline_ice_servers(&self, servers: &[String], now: SystemTime) -> Vec<String> {
        servers
            .iter()
            .map(|url| match mintable(url) {
                Some((scheme, host)) => {
                    let (username, password) = self.mint(now, self.server_ttl_secs);
                    format!(
                        "{scheme}{}:{}@{host}",
                        urlencoding::encode(&username),
                        urlencoding::encode(&password)
                    )
                }
                None => url.clone(),
            })
            .collect()
    }

    /// A username and password that expire `ttl_secs` after `now`.
    fn mint(&self, now: SystemTime, ttl_secs: u64) -> (String, String) {
        let now_secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let expiry = now_secs.saturating_add(ttl_secs);
        let id = uuid::Uuid::new_v4().simple();
        let username = format!("{expiry}:{id}");
        let password = password(&self.secret, &username);
        (username, password)
    }
}

/// `base64(HMAC-SHA1(secret, username))`.
fn password(secret: &str, username: &str) -> String {
    let mut mac = Hmac::<Sha1>::new_from_slice(secret.as_bytes())
        .expect("HMAC accepts a key of any length");
    mac.update(username.as_bytes());
    STANDARD.encode(mac.finalize().into_bytes())
}

/// The scheme (`turn:` or `turns:`) and the rest of a TURN URL that carries no
/// user and password.
fn mintable(url: &str) -> Option<(&'static str, &str)> {
    let (scheme, rest) = if let Some(rest) = url.strip_prefix("turn:") {
        ("turn:", rest)
    } else {
        ("turns:", url.strip_prefix("turns:")?)
    };
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    (!rest.contains('@')).then_some((scheme, rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const NOW_SECS: u64 = 1_700_000_000;

    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(NOW_SECS)
    }

    fn auth(secrets: &str) -> TurnAuth {
        TurnAuth::from_settings(Some(secrets), 3600, 2_592_000).expect("a secret is set")
    }

    /// `username` is `<expiry>:<32 hex digits>`; returns the expiry.
    fn expiry_of(username: &str) -> u64 {
        let (expiry, id) = username.split_once(':').expect("expiry:id");
        assert_eq!(id.len(), 32, "{username}");
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()), "{username}");
        expiry.parse().expect("expiry is a number")
    }

    /// HMAC-SHA1 test case 2 of RFC 2202, section 3: digest
    /// `effcdf6ae5eb2fa2d27416d5f184df9c259a7c79`, here in base64.
    #[test]
    fn password_matches_the_rfc_2202_vector() {
        assert_eq!(
            password("Jefe", "what do ya want for nothing?"),
            "7/zfauXrL6LSdBbV8YTfnCWafHk="
        );
    }

    /// The TURN REST form. The expected value is from Python's `hmac` and
    /// `hashlib.sha1`, not from this code.
    #[test]
    fn password_matches_a_turn_rest_username() {
        assert_eq!(
            password("north", "1700003600:alice"),
            "wjwSXO2ch1B6VaLTLMy2Avn5O9o="
        );
    }

    #[test]
    fn client_credential_expires_after_the_client_ttl() {
        let server = auth("north")
            .client_ice_server("turn:turn.example.com:3478", now())
            .expect("minted");
        assert_eq!(server.urls, "turn:turn.example.com:3478");
        let username = server.username.expect("username");
        assert_eq!(expiry_of(&username), NOW_SECS + 3600);
        assert_eq!(server.credential, Some(password("north", &username)));
    }

    #[test]
    fn rotation_mints_with_the_first_secret() {
        let server = auth("  north \n south ")
            .client_ice_server("turns:turn.example.com:5349", now())
            .expect("minted");
        let username = server.username.expect("username");
        assert_eq!(server.credential, Some(password("north", &username)));
    }

    #[test]
    fn each_call_mints_a_new_username() {
        let auth = auth("north");
        let username = || {
            auth.client_ice_server("turn:turn.example.com:3478", now())
                .and_then(|s| s.username)
        };
        assert_ne!(username(), username());
    }

    #[test]
    fn a_blank_secret_is_no_secret() {
        assert!(TurnAuth::from_settings(None, 3600, 3600).is_none());
        assert!(TurnAuth::from_settings(Some(" \n "), 3600, 3600).is_none());
    }

    #[test]
    fn stun_and_static_turn_entries_are_not_minted() {
        let servers: Vec<String> = [
            "stun:stun.example.com:3478",
            "turn:alice:secretpass@turn.example.com:3478",
            "turns://alice:secretpass@turn.example.com:5349",
        ]
        .map(String::from)
        .to_vec();
        let auth = auth("north");
        for url in &servers {
            assert!(auth.client_ice_server(url, now()).is_none(), "{url}");
        }
        assert_eq!(auth.pipeline_ice_servers(&servers, now()), servers);
    }

    #[test]
    fn pipeline_url_uses_the_server_ttl_and_is_percent_encoded() {
        let servers = vec!["turn:turn.example.com:3478?transport=tcp".to_string()];
        let minted = auth("north").pipeline_ice_servers(&servers, now());
        let userinfo = minted[0]
            .strip_prefix("turn:")
            .and_then(|rest| rest.strip_suffix("@turn.example.com:3478?transport=tcp"))
            .expect("turn:user:password@host?query");
        // One literal ':' between user and password, nothing else reserved.
        let (user, pass) = userinfo.split_once(':').expect("user:password");
        for part in [user, pass] {
            assert!(!part.contains([':', '/', '+', '=', '@']));
        }
        let user = urlencoding::decode(user).expect("user decodes");
        let pass = urlencoding::decode(pass).expect("password decodes");
        assert_eq!(expiry_of(&user), NOW_SECS + 2_592_000);
        assert_eq!(pass, password("north", &user));
    }

    #[test]
    fn debug_output_hides_the_secret() {
        let shown = format!("{:?}", auth("do-not-show"));
        assert!(!shown.contains("do-not-show"), "{shown}");
    }
}
