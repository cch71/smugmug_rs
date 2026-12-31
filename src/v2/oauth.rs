/*
 * Copyright (c) 2025 Craig Hamilton and Contributors.
 * Licensed under either of
 *  - Apache License, Version 2.0 <http://www.apache.org/licenses/LICENSE-2.0> OR
 *  - MIT license <http://opensource.org/licenses/MIT>
 *  at your option.
 */

//! OAuth1 (RFC 5849) request signing and the SmugMug login steps.
//!
//! Logging in to get an access token/secret takes three steps:
//! 1. [`oauth1_request_token`] gets a temporary request token.
//! 2. The user opens [`oauth1_authorize_url`] in a browser, approves access and is shown a
//!    six digit verifier (PIN) when the callback is `oob`.
//! 3. [`oauth1_access_token`] trades the request token and verifier for the access token,
//!    which is then used with [`crate::v2::Creds::from_tokens`].
//!
//! See [SmugMug OAuth Docs](https://api.smugmug.com/api/v2/doc/tutorial/authorization.html)

use crate::v2::errors::SmugMugError;
use base64::prelude::*;
use hmac::{Hmac, KeyInit, Mac};
use jiff::Timestamp;
use rand::RngExt;
use rand::distr::Alphanumeric;
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use std::time::Duration;
use urlencoding::encode as url_encode;

const OAUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// SmugMug endpoint for step 1 of the login
pub const OAUTH1_REQUEST_TOKEN_URL: &str =
    "https://secure.smugmug.com/services/oauth/1.0a/getRequestToken/";

/// SmugMug page the user approves access on in step 2 of the login
pub const OAUTH1_AUTHORIZE_URL: &str = "https://secure.smugmug.com/services/oauth/1.0a/authorize/";

/// SmugMug endpoint for step 3 of the login
pub const OAUTH1_ACCESS_TOKEN_URL: &str =
    "https://secure.smugmug.com/services/oauth/1.0a/getAccessToken/";

/// An OAuth1 token and its secret, either the temporary request token or the access token
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct OAuth1Token {
    pub token: String,
    pub secret: String,
}

impl std::fmt::Debug for OAuth1Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuth1Token")
            .field("token", &"xxx")
            .field("secret", &"xxx")
            .finish()
    }
}

/// Calculates the OAuth1 HMAC-SHA1 signature (RFC 5849 section 3.4).
///
/// `base_url` is the request url without its query, and `params` holds every `oauth_*`
/// parameter (other than `oauth_signature`) plus the request's query and form parameters,
/// all unencoded.
pub fn oauth1_signature(
    method: &str,
    base_url: &str,
    params: &[(&str, &str)],
    consumer_secret: &str,
    token_secret: Option<&str>,
) -> String {
    let mut encoded_params: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (url_encode(k).into_owned(), url_encode(v).into_owned()))
        .collect();
    encoded_params.sort();
    let param_str = encoded_params
        .iter()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join("&");

    let base_str = format!(
        "{}&{}&{}",
        method.to_uppercase(),
        url_encode(base_url),
        url_encode(&param_str)
    );
    let key = format!(
        "{}&{}",
        url_encode(consumer_secret),
        url_encode(token_secret.unwrap_or(""))
    );

    let mut mac =
        Hmac::<Sha1>::new_from_slice(key.as_bytes()).expect("HMAC can be initialized with key");
    mac.update(base_str.as_bytes());
    BASE64_STANDARD.encode(mac.finalize().into_bytes())
}

/// Creates the OAuth1 `Authorization` header value for a request.
///
/// The url's query parameters are included in the signature.  `token` is the token and its
/// secret, if there is one yet (there isn't for step 1 of the login).
pub fn oauth1_authorization_header(
    method: &str,
    url: &url::Url,
    consumer_key: &str,
    consumer_secret: &str,
    token: Option<(&str, &str)>,
) -> String {
    oauth1_authorization_header_with_params(method, url, consumer_key, consumer_secret, token, &[])
}

fn oauth1_authorization_header_with_params(
    method: &str,
    url: &url::Url,
    consumer_key: &str,
    consumer_secret: &str,
    token: Option<(&str, &str)>,
    extra_oauth_params: &[(&str, &str)],
) -> String {
    let nonce: String = rand::rng()
        .sample_iter(Alphanumeric)
        .take(32)
        .map(char::from)
        .collect();
    let timestamp = Timestamp::now().as_second().to_string();
    oauth1_authorization_header_with(
        method,
        url,
        consumer_key,
        consumer_secret,
        token,
        extra_oauth_params,
        &nonce,
        &timestamp,
    )
}

// Creates the Authorization header with the given nonce and timestamp
#[allow(clippy::too_many_arguments)]
fn oauth1_authorization_header_with(
    method: &str,
    url: &url::Url,
    consumer_key: &str,
    consumer_secret: &str,
    token: Option<(&str, &str)>,
    extra_oauth_params: &[(&str, &str)],
    nonce: &str,
    timestamp: &str,
) -> String {
    let mut oauth_params = vec![
        ("oauth_consumer_key", consumer_key),
        ("oauth_nonce", nonce),
        ("oauth_signature_method", "HMAC-SHA1"),
        ("oauth_timestamp", timestamp),
        ("oauth_version", "1.0"),
    ];
    if let Some((token, _)) = token {
        oauth_params.push(("oauth_token", token));
    }
    oauth_params.extend_from_slice(extra_oauth_params);

    // The signature covers the query too, but the url itself is signed without it
    let query: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let mut all_params = oauth_params.clone();
    all_params.extend(query.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let base_url = {
        let mut base_url = url.clone();
        base_url.set_query(None);
        base_url.set_fragment(None);
        base_url.to_string()
    };
    let signature = oauth1_signature(
        method,
        &base_url,
        &all_params,
        consumer_secret,
        token.map(|(_, secret)| secret),
    );
    oauth_params.push(("oauth_signature", &signature));

    format!(
        "OAuth {}",
        oauth_params
            .iter()
            .map(|(k, v)| format!("{}=\"{}\"", k, url_encode(v)))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Step 1 of the login: gets a temporary request token.
///
/// `callback` is where SmugMug sends the user after they approve access, or `oob` to show
/// them a verifier (PIN) to copy back into the app instead.
///
/// On native targets redirects are disabled and a 30-second timeout is applied; on browser
/// `wasm32-unknown-unknown` targets redirect and timeout behavior is controlled by Fetch.
pub async fn oauth1_request_token(
    consumer_key: &str,
    consumer_secret: &str,
    callback: &str,
) -> Result<OAuth1Token, SmugMugError> {
    request_oauth1_token(
        reqwest::Method::POST,
        OAUTH1_REQUEST_TOKEN_URL,
        &[("oauth_callback", callback)],
        consumer_key,
        consumer_secret,
        None,
        true,
        OAUTH_REQUEST_TIMEOUT,
    )
    .await
}

/// Step 2 of the login: the page the user opens to approve access for the request token.
///
/// `access` is `Public` or `Full`, and `permissions` is `Read`, `Add` or `Modify`.
pub fn oauth1_authorize_url(
    request_token: &OAuth1Token,
    access: &str,
    permissions: &str,
) -> Result<url::Url, SmugMugError> {
    Ok(url::Url::parse_with_params(
        OAUTH1_AUTHORIZE_URL,
        &[
            ("oauth_token", request_token.token.as_str()),
            ("access", access),
            ("permissions", permissions),
        ],
    )?)
}

/// Step 3 of the login: trades the request token and the verifier the user got in step 2 for
/// the access token.
///
/// On native targets redirects are disabled and a 30-second timeout is applied; on browser
/// `wasm32-unknown-unknown` targets redirect and timeout behavior is controlled by Fetch.
pub async fn oauth1_access_token(
    consumer_key: &str,
    consumer_secret: &str,
    request_token: &OAuth1Token,
    verifier: &str,
) -> Result<OAuth1Token, SmugMugError> {
    request_oauth1_token(
        reqwest::Method::GET,
        OAUTH1_ACCESS_TOKEN_URL,
        &[("oauth_verifier", verifier)],
        consumer_key,
        consumer_secret,
        Some((&request_token.token, &request_token.secret)),
        false,
        OAUTH_REQUEST_TIMEOUT,
    )
    .await
}

// Sends an OAuth1 signed request for a token with protocol parameters in the Authorization
// header, no redirects and a timeout on native targets, and no raw response bodies in errors.
#[allow(clippy::too_many_arguments)]
async fn request_oauth1_token(
    method: reqwest::Method,
    url: &str,
    extra_oauth_params: &[(&str, &str)],
    consumer_key: &str,
    consumer_secret: &str,
    token: Option<(&str, &str)>,
    require_callback_confirmed: bool,
    #[allow(unused_variables)] timeout: Duration,
) -> Result<OAuth1Token, SmugMugError> {
    let req_url = url::Url::parse(url)?;
    let auth_header = oauth1_authorization_header_with_params(
        method.as_str(),
        &req_url,
        consumer_key,
        consumer_secret,
        token,
        extra_oauth_params,
    );
    let client_builder = reqwest::Client::builder();
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    let client_builder = client_builder
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout);
    let resp = client_builder
        .build()?
        .request(method, req_url)
        .header("Authorization", auth_header)
        .send()
        .await?;

    let code = resp.status().as_u16();
    match code {
        429 => {
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            return Err(SmugMugError::ApiResponseTooManyRequests(retry_after));
        }
        300..=399 => {
            return Err(SmugMugError::Auth(format!(
                "HTTP {code}: unexpected OAuth redirect"
            )));
        }
        401 | 403 => return Err(SmugMugError::Auth(format!("HTTP {code}: unauthorized"))),
        400 => {
            return Err(SmugMugError::Auth(
                "HTTP 400: bad OAuth request".to_string(),
            ));
        }
        402 | 404..=499 => {
            return Err(SmugMugError::Auth(format!(
                "HTTP {code}: OAuth request rejected"
            )));
        }
        200..=299 => {}
        _ => {
            return Err(SmugMugError::ApiResponse(
                u32::from(code),
                format!("HTTP {code}: OAuth server error"),
            ));
        }
    }

    let body = resp.text().await?;
    parse_token_response(&body, require_callback_confirmed)
}

// Pulls the token and secret out of a form encoded token response
fn parse_token_response(
    resp: &str,
    require_callback_confirmed: bool,
) -> Result<OAuth1Token, SmugMugError> {
    let mut token = None;
    let mut secret = None;
    let mut callback_confirmed = None;
    for (k, v) in url::form_urlencoded::parse(resp.as_bytes()) {
        match k.as_ref() {
            "oauth_token" => token = Some(v.into_owned()),
            "oauth_token_secret" => secret = Some(v.into_owned()),
            "oauth_callback_confirmed" => callback_confirmed = Some(v.into_owned()),
            _ => {}
        }
    }
    if require_callback_confirmed && callback_confirmed.as_deref() != Some("true") {
        return Err(SmugMugError::Auth(
            "OAuth callback was not confirmed".to_string(),
        ));
    }
    match (token, secret) {
        (Some(token), Some(secret)) if !token.is_empty() && !secret.is_empty() => {
            Ok(OAuth1Token { token, secret })
        }
        _ => Err(SmugMugError::Auth(
            "OAuth token missing from response".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Worked example from https://developer.x.com/en/docs/authentication/oauth-1-0a/creating-a-signature
    const CONSUMER_KEY: &str = "xvz1evFS4wEEPTGEFPHBog";
    const CONSUMER_SECRET: &str = "kAcSOqF21Fu85e7zjz7ZN2U4ZRhfV3WpwPAoE3Z7kBw";
    const TOKEN: &str = "370773112-GmHxMAgYyLbNEtIKZeRNFsMKPR9EyMZeS9weJAEb";
    const TOKEN_SECRET: &str = "LswwdoUaIvS8ltyTt5jkRh4J50vUPVVHtR2YPi5kE";
    const NONCE: &str = "kYjzVBB8Y0ZFabxSWbWovY3uYSQ2pTgmZeNu2VS4cg";
    const TIMESTAMP: &str = "1318622958";
    const EXPECTED_SIGNATURE: &str = "hCtSmYh+iHYCEqBWrE7C7hYmtUk=";

    #[test]
    fn oauth1_signature_matches_published_example() {
        let params = [
            (
                "status",
                "Hello Ladies + Gentlemen, a signed OAuth request!",
            ),
            ("include_entities", "true"),
            ("oauth_consumer_key", CONSUMER_KEY),
            ("oauth_nonce", NONCE),
            ("oauth_signature_method", "HMAC-SHA1"),
            ("oauth_timestamp", TIMESTAMP),
            ("oauth_token", TOKEN),
            ("oauth_version", "1.0"),
        ];
        let signature = oauth1_signature(
            "POST",
            "https://api.twitter.com/1.1/statuses/update.json",
            &params,
            CONSUMER_SECRET,
            Some(TOKEN_SECRET),
        );
        assert_eq!(signature, EXPECTED_SIGNATURE);
    }

    // Same example with the parameters in the query, as the client sends them
    #[test]
    fn oauth1_header_signs_query_params() {
        let url = url::Url::parse_with_params(
            "https://api.twitter.com/1.1/statuses/update.json",
            &[
                ("include_entities", "true"),
                (
                    "status",
                    "Hello Ladies + Gentlemen, a signed OAuth request!",
                ),
            ],
        )
        .unwrap();
        let header = oauth1_authorization_header_with(
            "POST",
            &url,
            CONSUMER_KEY,
            CONSUMER_SECRET,
            Some((TOKEN, TOKEN_SECRET)),
            &[],
            NONCE,
            TIMESTAMP,
        );
        assert!(header.starts_with("OAuth oauth_consumer_key=\"xvz1evFS4wEEPTGEFPHBog\""));
        assert!(header.contains(&format!(
            "oauth_signature=\"{}\"",
            url_encode(EXPECTED_SIGNATURE)
        )));
        assert!(header.contains(&format!("oauth_token=\"{}\"", TOKEN)));
        // Query params are signed but not sent in the header
        assert!(!header.contains("status"));
    }

    #[test]
    fn oauth1_header_without_token() {
        let url =
            url::Url::parse_with_params(OAUTH1_REQUEST_TOKEN_URL, &[("oauth_callback", "oob")])
                .unwrap();
        let header = oauth1_authorization_header("POST", &url, CONSUMER_KEY, CONSUMER_SECRET, None);
        assert!(!header.contains("oauth_token="));
        assert!(header.contains("oauth_signature=\""));
    }

    #[test]
    fn oauth1_header_includes_callback_in_header_and_signature() {
        let url = url::Url::parse(OAUTH1_REQUEST_TOKEN_URL).unwrap();
        let header = oauth1_authorization_header_with(
            "POST",
            &url,
            CONSUMER_KEY,
            CONSUMER_SECRET,
            None,
            &[("oauth_callback", "http://127.0.0.1:12345/")],
            NONCE,
            TIMESTAMP,
        );
        assert!(header.contains("oauth_callback=\"http%3A%2F%2F127.0.0.1%3A12345%2F\""));
        assert!(!header.contains("oauth_token="));
    }

    #[test]
    fn parses_token_response() {
        let token = parse_token_response(
            "oauth_token=abc&oauth_token_secret=d%2Bef&oauth_callback_confirmed=true",
            true,
        )
        .unwrap();
        assert_eq!(token.token, "abc");
        assert_eq!(token.secret, "d+ef");

        // Access token step does not require oauth_callback_confirmed.
        let access = parse_token_response("oauth_token=abc&oauth_token_secret=def", false).unwrap();
        assert_eq!(access.token, "abc");

        // Missing, empty, or unconfirmed values fail without leaking response text.
        for (body, require_confirmed) in [
            ("oauth_problem=SECRET_LEAK", false),
            ("oauth_token=&oauth_token_secret=SECRET_LEAK", false),
            ("oauth_token=abc&oauth_token_secret=", false),
            ("oauth_token=abc&oauth_token_secret=SECRET_LEAK", true),
            (
                "oauth_token=abc&oauth_token_secret=SECRET_LEAK&oauth_callback_confirmed=false",
                true,
            ),
            (
                "oauth_token=abc&oauth_token_secret=SECRET_LEAK&oauth_callback_confirmed=maybe",
                true,
            ),
        ] {
            let err = parse_token_response(body, require_confirmed).unwrap_err();
            assert!(!err.to_string().contains("SECRET_LEAK"), "{err}");
        }
    }

    #[test]
    fn authorize_url_has_token_and_access() {
        let token = OAuth1Token {
            token: "abc".to_string(),
            secret: "def".to_string(),
        };
        let url = oauth1_authorize_url(&token, "Full", "Modify").unwrap();
        assert_eq!(
            url.as_str(),
            "https://secure.smugmug.com/services/oauth/1.0a/authorize/?oauth_token=abc&access=Full&permissions=Modify"
        );
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[tokio::test]
    async fn oauth_token_requests_block_redirects_redact_bodies_and_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_addr = other.local_addr().unwrap();
        let other_hit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let other_hit_bg = other_hit.clone();
        let other_srv = tokio::spawn(async move {
            if other.accept().await.is_ok() {
                other_hit_bg.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap();
                let head = std::str::from_utf8(&buf[..n]).unwrap();
                let target = head.split_whitespace().nth(1).unwrap();
                if target == "/stall" {
                    futures::future::pending::<()>().await;
                }
                let resp = if target == "/redirect" {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{other_addr}/steal\r\nContent-Length: 11\r\nConnection: close\r\n\r\nSECRET_302!"
                    )
                } else {
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 11\r\nConnection: close\r\n\r\nSECRET_401!"
                        .to_string()
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        for (path, secret) in [("/redirect", "SECRET_302"), ("/bad", "SECRET_401")] {
            let err = request_oauth1_token(
                reqwest::Method::POST,
                &format!("http://{addr}{path}"),
                &[("oauth_callback", "oob")],
                CONSUMER_KEY,
                CONSUMER_SECRET,
                None,
                true,
                OAUTH_REQUEST_TIMEOUT,
            )
            .await
            .unwrap_err();
            assert!(!err.to_string().contains(secret), "leaked body: {err}");
        }
        assert!(!other_hit.load(std::sync::atomic::Ordering::SeqCst));

        let err = request_oauth1_token(
            reqwest::Method::POST,
            &format!("http://{addr}/stall"),
            &[("oauth_callback", "oob")],
            CONSUMER_KEY,
            CONSUMER_SECRET,
            None,
            true,
            Duration::from_millis(80),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SmugMugError::Request(ref e) if e.is_timeout()));

        srv.abort();
        other_srv.abort();
    }
}
